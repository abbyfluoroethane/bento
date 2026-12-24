//! Which image versions the overlays on this machine are backed by, read
//! from the overlays themselves.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use crate::store::{Error, Result, Store, io_error};

/// The first four bytes of every qcow2 file.
const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";

/// The longest backing file name the qcow2 format allows.
const MAX_BACKING_NAME: u32 = 1023;

impl Store {
    /// The file names of the versions that back an overlay in the overlay
    /// directory. An overlay that cannot be read is an error, so the caller
    /// deletes nothing on a guess. The caller holds the store lock, so no
    /// overlay create runs meanwhile.
    pub(crate) async fn backing_files(&self) -> Result<HashSet<OsString>> {
        let Some(dir) = self.overlay_dir.clone() else {
            return Ok(HashSet::new());
        };
        tokio::task::spawn_blocking(move || scan(&dir))
            .await
            .map_err(Error::Task)?
    }
}

fn scan(dir: &Path) -> Result<HashSet<OsString>> {
    let context = || format!("read the overlays in {}", dir.display());
    let mut names = HashSet::new();
    for entry in std::fs::read_dir(dir).map_err(|error| io_error(context(), error))? {
        let path = entry.map_err(|error| io_error(context(), error))?.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "qcow2")
            || path.is_dir()
        {
            continue;
        }
        match backing_file(&path) {
            // The name is the content address, so it is enough, and it
            // still matches when the image directory moved.
            Ok(Some(backing)) => names.extend(backing.file_name().map(OsString::from)),
            Ok(None) => {}
            // Removed since the listing.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io_error(
                    format!("read the backing file of {}", path.display()),
                    error,
                ));
            }
        }
    }
    Ok(names)
}

/// Reads the backing file name from a qcow2 header: big-endian, the offset
/// of the name at byte 8 and its length at byte 16. `None` for a file that
/// is not qcow2 or stands alone. `qemu-img info` is not used, because it
/// refuses the locked disk of a running guest.
fn backing_file(path: &Path) -> io::Result<Option<PathBuf>> {
    let mut file = File::open(path)?;
    let mut header = [0_u8; 20];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        // Too short to be qcow2, such as a copy that has just begun.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let (magic, rest) = header.split_at(4);
    if magic != QCOW2_MAGIC {
        return Ok(None);
    }
    let offset = u64::from_be_bytes(rest[4..12].try_into().expect("eight bytes"));
    let length = u32::from_be_bytes(rest[12..16].try_into().expect("four bytes"));
    if offset == 0 || length == 0 {
        return Ok(None);
    }
    if length > MAX_BACKING_NAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a backing file name of {length} bytes"),
        ));
    }
    let mut name = vec![0_u8; length as usize];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut name)?;
    Ok(Some(PathBuf::from(OsString::from_vec(name))))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The start of a qcow2 file whose backing file is `backing`.
    pub(crate) fn qcow2_backed_by(backing: &Path) -> Vec<u8> {
        let name = backing.as_os_str().as_encoded_bytes();
        let mut bytes = QCOW2_MAGIC.to_vec();
        bytes.extend(3_u32.to_be_bytes());
        bytes.extend(512_u64.to_be_bytes());
        bytes.extend(u32::try_from(name.len()).unwrap().to_be_bytes());
        bytes.resize(512, 0);
        bytes.extend(name);
        bytes
    }

    #[test]
    fn reads_the_backing_file_of_an_overlay() {
        let temp = tempfile::tempdir().unwrap();
        let overlay = temp.path().join("a.qcow2");
        let base = Path::new("/var/lib/bento/images/sha256-ab.qcow2");
        std::fs::write(&overlay, qcow2_backed_by(base)).unwrap();
        assert_eq!(backing_file(&overlay).unwrap().as_deref(), Some(base));
    }

    #[test]
    fn a_scan_skips_what_has_no_backing_file_and_refuses_a_damaged_overlay() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("empty.qcow2"), b"").unwrap();
        std::fs::write(temp.path().join("raw.qcow2"), vec![0_u8; 4096]).unwrap();
        std::fs::write(temp.path().join("seed.iso"), b"seed").unwrap();
        assert!(scan(temp.path()).unwrap().is_empty());

        let mut cut = qcow2_backed_by(Path::new("/images/sha256-ab.qcow2"));
        cut.truncate(100);
        std::fs::write(temp.path().join("cut.qcow2"), cut).unwrap();
        assert!(scan(temp.path()).is_err());
        assert!(scan(&temp.path().join("absent")).is_err());
    }
}
