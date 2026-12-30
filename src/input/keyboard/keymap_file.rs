use std::ffi::CString;
use std::os::unix::io::{AsFd, BorrowedFd};
use std::sync::Arc;

use siphasher::sip128::SipHasher;
use tracing::error;
use xkbcommon::xkb::{KEYMAP_FORMAT_TEXT_V1, Keymap};

use crate::utils::SealedFile;

/// Unique ID for a keymap
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeymapFileId([u8; 16]);

impl KeymapFileId {
    fn for_keymap(keymap: &str) -> Self {
        // Use a hash, so `keymap` events aren't sent when keymap hasn't changed, particularly
        // with `virtual-keyboard-unstable-v1`.
        Self(SipHasher::new().hash(keymap.as_bytes()).as_bytes())
    }
}

/// Wraps an XKB keymap into a sealed file or stores as just a string for sending to WlKeyboard over an fd
///
/// This is a reference-counted wrapper over the file.
#[derive(Clone, Debug)]
pub struct KeymapFile(Arc<KeymapFileInner>);

#[derive(Debug)]
struct KeymapFileInner {
    sealed: Option<SealedFile>,
    keymap: String,
    id: KeymapFileId,
}

impl KeymapFile {
    /// Turn the keymap into a string using KEYMAP_FORMAT_TEXT_V1, create a sealed file for it, and store the string
    pub fn new(keymap: &Keymap) -> Self {
        let keymap = keymap.get_as_string(KEYMAP_FORMAT_TEXT_V1);
        let sealed = Self::seal(&keymap);

        if let Err(err) = sealed.as_ref() {
            error!("Error when creating sealed keymap file: {}", err);
        }

        Self::with_file(keymap, sealed.ok())
    }

    /// Like [`Self::new`], for a keymap in KEYMAP_FORMAT_TEXT_V1 that clients are to get as it is
    ///
    /// Fails if there is no sealed file, so sending this one never has to write a file where that is shareable.
    pub fn from_text(keymap: String) -> std::io::Result<Self> {
        let sealed = Self::seal(&keymap)?;
        Ok(Self::with_file(keymap, Some(sealed)))
    }

    fn seal(keymap: &str) -> std::io::Result<SealedFile> {
        SealedFile::with_content(c"smithay-keymap", &CString::new(keymap)?)
    }

    fn with_file(keymap: String, sealed: Option<SealedFile>) -> Self {
        Self(Arc::new(KeymapFileInner {
            id: KeymapFileId::for_keymap(&keymap),
            sealed,
            keymap,
        }))
    }

    #[cfg(feature = "wayland_frontend")]
    /// Run a closure with the file descriptor to ensure safety
    ///
    /// Without `supports_sealed` the file is one that can be mapped with `MAP_SHARED`. Only where the sealed
    /// one cannot, a file is written for this call.
    pub fn with_fd<F>(&self, supports_sealed: bool, cb: F) -> Result<(), std::io::Error>
    where
        F: FnOnce(BorrowedFd<'_>, usize),
    {
        use std::{io::Write, path::PathBuf};

        if let Some(file) = self
            .0
            .sealed
            .as_ref()
            .filter(|file| supports_sealed || file.is_shareable())
        {
            cb(file.as_fd(), file.size());
        } else {
            let dir = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);

            let mut file = tempfile::tempfile_in(dir)?;
            file.write_all(self.0.keymap.as_bytes())?;
            file.write_all(&[0])?;
            file.flush()?;

            // +1 for null
            cb(file.as_fd(), self.0.keymap.len() + 1);
        }
        Ok(())
    }

    /// Send the keymap contained within to a WlKeyboard
    pub fn send(
        &self,
        keyboard: &wayland_server::protocol::wl_keyboard::WlKeyboard,
    ) -> Result<(), std::io::Error> {
        use wayland_server::{Resource, protocol::wl_keyboard::KeymapFormat};

        self.with_fd(keyboard.version() >= 7, |fd, size| {
            keyboard.keymap(KeymapFormat::XkbV1, fd, size as u32);
        })
    }

    /// Get this keymap's unique ID.
    pub fn id(&self) -> KeymapFileId {
        self.0.id
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0.keymap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xkbcommon::xkb;

    #[test]
    fn test_keymap_file_id() {
        let id1 = KeymapFileId::for_keymap("keymap data 1");
        let id2 = KeymapFileId::for_keymap("keymap data 2");
        let id3 = KeymapFileId::for_keymap("keymap data 1");

        assert_ne!(id1, id2);
        assert_eq!(id1, id3);
    }

    #[test]
    fn test_keymap_file_creation() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let xkb_config = crate::input::keyboard::XkbConfig::default();
        let keymap = xkb_config.compile_keymap(&context).unwrap();
        let keymap_file = KeymapFile::new(&keymap);

        assert_ne!(keymap_file.id().0, [0_u8; 16]);
    }

    #[cfg(all(feature = "wayland_frontend", target_os = "linux"))]
    #[test]
    fn test_keymap_file_is_shared_and_read_only() {
        use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};

        let file = KeymapFile::from_text("keymap".into()).unwrap();
        let mut files = Vec::new();
        for supports_sealed in [false, true] {
            file.with_fd(supports_sealed, |fd, size| {
                files.push(rustix::fs::fstat(fd).unwrap().st_ino);
                assert_eq!(size, 7);
                let map =
                    |access| unsafe { mmap(std::ptr::null_mut(), size, access, MapFlags::SHARED, fd, 0) };
                let read = map(ProtFlags::READ).unwrap();
                assert_eq!(
                    unsafe { std::slice::from_raw_parts(read.cast::<u8>(), size) },
                    b"keymap\0"
                );
                unsafe { munmap(read, size) }.unwrap();
                assert!(map(ProtFlags::READ | ProtFlags::WRITE).is_err());
                assert!(rustix::io::pwrite(fd, b"x", 0).is_err());
            })
            .unwrap();
        }
        assert_eq!(files[0], files[1]);
    }

    #[test]
    fn test_keymap_text_with_a_zero_is_no_file() {
        assert!(KeymapFile::from_text("key\0map".into()).is_err());
    }
}
