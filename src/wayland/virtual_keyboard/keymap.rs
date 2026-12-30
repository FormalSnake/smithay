//! Keymaps that clients send, from the request to the compiled keymap.

use std::{fs::File, io, os::unix::fs::FileExt, os::unix::io::OwnedFd};

use tracing::warn;
use xkbcommon::xkb;

/// The size in bytes of the largest keymap that is accepted from a client, with its terminating zero.
///
/// The largest layout of xkeyboard-config 2.46 (`de(neo)`) takes 44 KiB the way libxkbcommon writes it, and the four largest
/// ones in a single keymap take 64 KiB.
pub const MAX_KEYMAP_SIZE: usize = 256 * 1024;

/// An `xkb_v1` keymap as a client sent it, which is neither read nor compiled yet.
///
/// Its size is at most [`MAX_KEYMAP_SIZE`]. That limits what is read and not how long it takes to compile: every
/// `include` in it has libxkbcommon read and parse a file.
#[derive(Debug)]
pub struct ClientKeymap {
    fd: OwnedFd,
    size: usize,
}

impl ClientKeymap {
    /// Returns [`None`] for a size over [`MAX_KEYMAP_SIZE`].
    pub fn new(fd: OwnedFd, size: usize) -> Option<Self> {
        (size <= MAX_KEYMAP_SIZE).then_some(Self { fd, size })
    }

    /// The file and its size, for [`Self::new`] in another process.
    pub fn into_parts(self) -> (OwnedFd, usize) {
        (self.fd, self.size)
    }

    /// Reads and compiles the keymap. Returns [`None`] if it is not a valid one, which
    /// one that is empty, shorter than its size or not UTF-8 is not either.
    ///
    /// This blocks and can take forever: the client decides what kind of file it sends,
    /// and a keymap can include any file by its path, also a pipe. It may be called on
    /// any thread, but only a process of its own can be ended.
    pub fn compile(self) -> Option<xkb::Keymap> {
        let text = match self.read() {
            Ok(text) => text,
            Err(err) => {
                warn!("Failed to read virtual keyboard keymap: {err:?}");
                return None;
            }
        };
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        if keymap.is_none() {
            warn!("Failed to compile virtual keyboard keymap");
        }
        keymap
    }

    /// The file is read and not mapped, since the client can make it shorter at any time and reading a mapping past the end
    /// of its file raises SIGBUS.
    fn read(self) -> io::Result<String> {
        let mut text = vec![0; self.size];
        File::from(self.fd).read_exact_at(&mut text, 0)?;
        String::from_utf8(text).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    const KEYMAP: &str = "xkb_keymap { xkb_keycodes { <K> = 38; }; xkb_types { }; xkb_compat { }; \
                          xkb_symbols { key <K> { [ z ] }; }; };\0";

    fn file(content: &[u8]) -> OwnedFd {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(content).unwrap();
        file.into()
    }

    #[test]
    fn keymap_is_compiled() {
        let keymap = ClientKeymap::new(file(KEYMAP.as_bytes()), KEYMAP.len()).unwrap();
        assert!(keymap.compile().is_some());
    }

    #[test]
    fn size_is_limited() {
        let most = MAX_KEYMAP_SIZE;
        assert!(ClientKeymap::new(file(b""), most).is_some());
        assert!(ClientKeymap::new(file(b""), most + 1).is_none());
        assert!(ClientKeymap::new(file(b""), usize::MAX).is_none());
    }

    #[test]
    fn file_shorter_than_its_size_is_no_keymap() {
        let keymap = ClientKeymap::new(file(KEYMAP.as_bytes()), MAX_KEYMAP_SIZE).unwrap();
        assert!(keymap.compile().is_none());
    }

    #[test]
    fn keymap_that_is_no_utf8_is_none() {
        // xkbcommon reads the first one, as the byte is in a comment.
        for byte in [&b"e"[..], b"\xe9"] {
            let text = [b"// caf", byte, b"\n", KEYMAP.as_bytes()].concat();
            let keymap = ClientKeymap::new(file(&text), text.len()).unwrap();
            assert_eq!(keymap.compile().is_some(), byte == b"e");
        }
    }

    #[test]
    fn empty_keymap_is_none() {
        for content in [&b""[..], b"\0"] {
            let keymap = ClientKeymap::new(file(content), content.len()).unwrap();
            assert!(keymap.compile().is_none());
        }
    }
}
