use std::{
    cell::Cell,
    mem::{self, ManuallyDrop},
    num::NonZeroUsize,
    os::unix::io::{AsFd, BorrowedFd, OwnedFd},
    ptr,
    sync::{
        Arc, LazyLock, OnceLock, RwLock,
        mpsc::{Sender, channel},
    },
    thread,
};

use rustix::mm;
use tracing::{debug, instrument, trace};

// Dropping Pool is actually pretty slow. Unmapping the memory can take 1-2 ms, but the real
// offender is closing the file descriptor, which I've seen take up to 6 ms. It's waiting on some
// spinlock in the kernel.
//
// Blocking the main thread for 6 ms is quite bad. In fact, 6 ms is almost the entire time budget
// for a 165 Hz frame. To make matters worse, some clients will cause repeated creation and
// dropping of shm pools, like Firefox during a focus-out animation. This results in dropped
// frames.
//
// To work around this problem, we spawn a separate thread whose sole purpose is dropping stuff we
// send it through a channel.
static DROP_THIS: LazyLock<Sender<Slow>> = LazyLock::new(|| {
    let (tx, rx) = channel();
    thread::Builder::new()
        .name("Shm dropping thread".to_owned())
        .spawn(move || {
            while let Ok(x) = rx.recv() {
                profiling::scope!("dropping Pool");
                drop(x);
            }
        })
        .unwrap();
    tx
});

thread_local!(static SIGBUS_GUARD: Cell<(*const MemMap, bool)> = const { Cell::new((ptr::null_mut(), false)) });

static OLD_SIGBUS_HANDLER: OnceLock<libc::sigaction> = OnceLock::new();

enum Slow {
    Map { _map: MemMap },
    Fd { _fd: OwnedFd },
}

/// The file of a client, and the memory it is mapped to.
#[derive(Debug)]
pub struct Pool {
    map: RwLock<Arc<Map>>,
    fd: ManuallyDrop<OwnedFd>,
}

/// The memory of a pool as it was at one moment. A resize of the pool makes a new one and leaves this one to its readers.
#[derive(Debug)]
pub struct Map(ManuallyDrop<MemMap>);

pub enum ResizeError {
    InvalidSize,
    MremapFailed,
}

impl Pool {
    #[instrument(level = "trace", skip_all, name = "wayland_shm")]
    pub fn new(fd: OwnedFd, size: NonZeroUsize) -> Result<Self, OwnedFd> {
        let memmap = match MemMap::new(fd.as_fd(), size) {
            Ok(memmap) => memmap,
            Err(_) => {
                return Err(fd);
            }
        };
        trace!(fd = ?fd, size = ?size, "Creating new shm pool");
        Ok(Self {
            map: RwLock::new(Arc::new(Map(ManuallyDrop::new(memmap)))),
            fd: ManuallyDrop::new(fd),
        })
    }

    pub fn resize(&self, newsize: NonZeroUsize) -> Result<(), ResizeError> {
        let oldsize = self.size();

        if oldsize > usize::from(newsize) {
            return Err(ResizeError::InvalidSize);
        }

        trace!(fd = ?self.fd, oldsize = oldsize, newsize = ?newsize, "Resizing shm pool");
        let memmap = MemMap::new(self.fd.as_fd(), newsize).map_err(|()| {
            debug!(fd = ?self.fd, oldsize = oldsize, newsize = ?newsize, "SHM pool resize failed");
            ResizeError::MremapFailed
        })?;
        *self.map.write().unwrap() = Arc::new(Map(ManuallyDrop::new(memmap)));
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.map.read().unwrap().0.size()
    }

    /// The memory as it is now
    pub fn map(&self) -> Arc<Map> {
        self.map.read().unwrap().clone()
    }

    pub fn with_data<T, F: FnOnce(*const u8, usize) -> T>(&self, f: F) -> Result<T, ()> {
        self.map().with_data(|ptr, size| f(ptr as *const _, size))
    }

    pub fn with_data_mut<T, F: FnOnce(*mut u8, usize) -> T>(&self, f: F) -> Result<T, ()> {
        self.map().with_data(f)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: this is the drop, so nothing uses it after this
        let fd = unsafe { ManuallyDrop::take(&mut self.fd) };
        let _ = DROP_THIS.send(Slow::Fd { _fd: fd });
    }
}

impl Map {
    /// Fails when the file turned out to be shorter than the pool. What was read is zeroes from there on.
    #[instrument(level = "trace", skip_all, name = "wayland_shm")]
    pub fn with_data<T, F: FnOnce(*mut u8, usize) -> T>(&self, f: F) -> Result<T, ()> {
        // Place the sigbus handler
        unsafe { place_sigbus_handler() };

        trace!(map = ?self.0, "Buffer access on shm pool");

        // Prepare the access
        SIGBUS_GUARD.with(|guard| {
            let (p, _) = guard.get();
            if !p.is_null() {
                // Recursive call of this method is not supported
                panic!("Recursive access to a SHM pool content is not supported.");
            }
            guard.set((&*self.0 as *const MemMap, false))
        });

        let t = f(self.0.ptr, self.0.size);

        // Cleanup Post-access
        SIGBUS_GUARD.with(|guard| {
            let (_, triggered) = guard.get();
            guard.set((ptr::null_mut(), false));
            if triggered {
                debug!(map = ?self.0, "SIGBUS caught on access on shm pool");
                Err(())
            } else {
                Ok(t)
            }
        })
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: this is the drop, so nothing uses it after this
        let map = unsafe { ManuallyDrop::take(&mut self.0) };
        let _ = DROP_THIS.send(Slow::Map { _map: map });
    }
}

#[derive(Debug)]
struct MemMap {
    ptr: *mut u8,
    size: usize,
}

// SAFETY: The map is owned, and is unmapped with it only.
unsafe impl Send for MemMap {}
// SAFETY: Its memory is the client's as well, which can write to it at any time. So it is only given out as a raw pointer.
unsafe impl Sync for MemMap {}

impl MemMap {
    fn new(fd: BorrowedFd<'_>, size: NonZeroUsize) -> Result<MemMap, ()> {
        Ok(MemMap {
            ptr: unsafe { map(fd, size) }?,
            size: size.into(),
        })
    }

    fn size(&self) -> usize {
        self.size
    }

    fn contains(&self, ptr: *mut u8) -> bool {
        ptr >= self.ptr && ptr < unsafe { self.ptr.add(self.size) }
    }

    fn nullify(&self) -> Result<(), ()> {
        unsafe { nullify_map(self.ptr, self.size) }
    }
}

impl Drop for MemMap {
    fn drop(&mut self) {
        let _ = unsafe { unmap(self.ptr, self.size) };
    }
}

/// A simple wrapper with some default arguments for `nix::mman::mmap`.
unsafe fn map(fd: BorrowedFd<'_>, size: NonZeroUsize) -> Result<*mut u8, ()> {
    let ret = unsafe {
        mm::mmap(
            ptr::null_mut(),
            size.into(),
            mm::ProtFlags::READ | mm::ProtFlags::WRITE,
            mm::MapFlags::SHARED,
            fd,
            0,
        )
    };
    ret.map(|p| p as *mut u8).map_err(|_| ())
}

/// A simple wrapper for `nix::mman::munmap`.
#[profiling::function]
unsafe fn unmap(ptr: *mut u8, size: usize) -> Result<(), ()> {
    let ret = unsafe { mm::munmap(ptr as *mut _, size) };
    ret.map_err(|_| ())
}

unsafe fn nullify_map(ptr: *mut u8, size: usize) -> Result<(), ()> {
    let ret = unsafe {
        mm::mmap_anonymous(
            ptr as *mut std::ffi::c_void,
            size,
            mm::ProtFlags::READ | mm::ProtFlags::WRITE,
            mm::MapFlags::PRIVATE | mm::MapFlags::FIXED,
        )
    };
    ret.map(|_| ()).map_err(|_| ())
}

/// The sigbus handler will be placed only once
unsafe fn place_sigbus_handler() {
    let _ = OLD_SIGBUS_HANDLER.get_or_init(|| {
        // create our sigbus handler
        unsafe {
            // We use `mem::zeroed()` because regular struct init as well as struct update syntax require all fields to be public
            // and libc does not guarantee that for all targets
            let mut action: libc::sigaction = mem::zeroed();
            action.sa_sigaction = sigbus_handler as *const () as _;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;

            let mut old_action = mem::zeroed();
            if libc::sigaction(libc::SIGBUS, &action, &mut old_action) == -1 {
                let e = rustix::io::Errno::from_raw_os_error(errno::errno().0);
                panic!("sigaction failed for SIGBUS handler: {e:?}");
            }

            old_action
        }
    });
}

unsafe fn reraise_sigbus() {
    // reset the old sigaction
    unsafe {
        libc::sigaction(libc::SIGBUS, OLD_SIGBUS_HANDLER.get().unwrap(), ptr::null_mut());
        libc::raise(libc::SIGBUS);
    }
}

extern "C" fn sigbus_handler(_signum: libc::c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    let faulty_ptr = unsafe { siginfo_si_addr(info) } as *mut u8;
    SIGBUS_GUARD.with(|guard| {
        let (memmap, _) = guard.get();
        match unsafe { memmap.as_ref() }.map(|m| (m, m.contains(faulty_ptr))) {
            Some((m, true)) => {
                // we are in a faulty memory pool !
                // remember that it was faulty
                guard.set((memmap, true));
                // nullify the pool
                if m.nullify().is_err() {
                    // something terrible occurred !
                    unsafe { reraise_sigbus() }
                }
            }
            _ => {
                // something else occurred, let's die honorably
                unsafe { reraise_sigbus() }
            }
        }
    });
}

/// This was shamelessly stolen from rustc's source
/// so I expect it to work whenever rust works
/// I guess it's good enough?
///
/// SAFETY:
/// The returned pointer points to a struct. Make sure that you use it
/// appropriately.
#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn siginfo_si_addr(info: *mut libc::siginfo_t) -> *mut libc::c_void {
    #[repr(C)]
    #[allow(non_camel_case_types)]
    struct siginfo_t {
        a: [libc::c_int; 3], // si_signo, si_errno, si_code
        si_addr: *mut libc::c_void,
    }

    unsafe { (*(info as *const siginfo_t)).si_addr }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
unsafe fn siginfo_si_addr(info: *mut libc::siginfo_t) -> *mut libc::c_void {
    unsafe { (*info).si_addr as _ }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread};

    use super::*;

    const PAGE: usize = 4096;

    fn pool(file: usize, size: usize) -> Pool {
        let fd = rustix::fs::memfd_create("pool", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::io::write(&fd, &vec![7; file]).unwrap();
        Pool::new(fd, NonZeroUsize::new(size).unwrap()).unwrap()
    }

    fn last(map: &Map) -> Result<u8, ()> {
        map.with_data(|ptr, size| unsafe { ptr.add(size - 1).read_volatile() })
    }

    #[test]
    fn a_file_cut_short_is_an_error_on_another_thread() {
        let pool = pool(2 * PAGE, 2 * PAGE);
        let map = pool.map();
        assert_eq!(last(&map), Ok(7));
        rustix::fs::ftruncate(&*pool.fd, PAGE as u64).unwrap();
        // The client can have destroyed everything by now
        drop(pool);
        let reader = thread::spawn(move || (last(&map), last(&map)));
        assert_eq!(reader.join().unwrap(), (Err(()), Ok(0)));
    }

    #[test]
    fn a_resize_waits_for_no_reader() {
        let pool = pool(3 * PAGE, PAGE);
        let map = pool.map();
        let ((reading, starts), (resized, goes_on)) = (mpsc::channel(), mpsc::channel());
        let reader = thread::spawn(move || {
            map.with_data(|ptr, size| {
                reading.send(()).unwrap();
                goes_on.recv().unwrap();
                (size, unsafe { ptr.add(size - 1).read_volatile() })
            })
        });
        starts.recv().unwrap();
        assert!(pool.resize(NonZeroUsize::new(3 * PAGE).unwrap()).is_ok());
        assert_eq!(pool.size(), 3 * PAGE);
        assert_eq!(last(&pool.map()), Ok(7));
        resized.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), Ok((PAGE, 7)));
    }
}
