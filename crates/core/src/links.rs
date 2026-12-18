//! Which folder entries are links that Squeeze must not walk into, back up,
//! compress or restore through.
//!
//! Only real links are skipped: symbolic links (file or folder) and, on
//! Windows, junctions / mounted folders (`IO_REPARSE_TAG_MOUNT_POINT`). Other
//! reparse points are ordinary files and folders: OneDrive / cloud
//! placeholders (`0x9000_xxxx`), dedup, CompactOS (`WOF`), app execution
//! aliases and so on. The scanner and the backup restore share
//! [`link_reason`], so a folder the scan walks is also one restore writes into.
//!
//! The tag classification is a pure function ([`link_reason`]) so it is tested
//! on every platform; reading the tag ([`entry_link`]) is per platform. The
//! Windows path has been type-checked but not run on Windows.

use std::fs::Metadata;
use std::path::Path;

/// `IO_REPARSE_TAG_SYMLINK` (symbolic link, file or folder).
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// `IO_REPARSE_TAG_MOUNT_POINT` (junction or volume mount point).
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// The "name surrogate" bit: the entry stands for another named entity.
/// Rust's std reports every such entry as a symlink on Windows, so the
/// walker cannot treat it as an ordinary file or folder.
const NAME_SURROGATE_BIT: u32 = 0x2000_0000;

/// Why an entry is skipped as a link, or `None` for an ordinary entry.
///
/// `is_symlink` is what the platform's metadata says (on Windows: a name
/// surrogate reparse point); `reparse_tag` is the entry's own reparse tag when
/// it carries `FILE_ATTRIBUTE_REPARSE_POINT` (Windows only; `None` elsewhere
/// and for entries without the attribute).
pub fn link_reason(is_symlink: bool, reparse_tag: Option<u32>) -> Option<String> {
    match reparse_tag {
        Some(IO_REPARSE_TAG_SYMLINK) => Some("symbolic link; not followed".into()),
        Some(IO_REPARSE_TAG_MOUNT_POINT) => Some("junction or mounted folder; not followed".into()),
        // Another name surrogate (WSL symlink, container link, ...): std sees
        // a symlink, so it can be neither walked nor read as a file safely.
        Some(t) if t & NAME_SURROGATE_BIT != 0 => Some(format!("link of another kind (reparse tag 0x{t:08X}); not followed")),
        // Cloud placeholder, dedup, CompactOS, app execution alias, ...
        Some(_) => None,
        None if is_symlink => Some("symbolic link; not followed".into()),
        None => None,
    }
}

/// [`link_reason`] for an entry, from its own (not followed) metadata.
/// An error means the reparse tag could not be read; callers treat the entry
/// as unreadable (scan) or as a link (restore), never as ordinary.
pub fn entry_link(path: &Path, meta: &Metadata) -> std::io::Result<Option<String>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            let tag = reparse_tag(path)?;
            return Ok(link_reason(meta.file_type().is_symlink(), Some(tag)));
        }
        Ok(link_reason(meta.file_type().is_symlink(), None))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(link_reason(meta.file_type().is_symlink(), None))
    }
}

/// The entry's own reparse tag (the reparse point is opened, not followed, so
/// a cloud placeholder is not downloaded).
#[cfg(windows)]
fn reparse_tag(path: &Path) -> std::io::Result<u32> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO { FileAttributes: 0, ReparseTag: 0 };
    // SAFETY: the handle is open for the call; the buffer is a properly sized
    // FILE_ATTRIBUTE_TAG_INFO that outlives it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle() as _,
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.ReparseTag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_symlinks_and_junctions_are_links() {
        assert!(link_reason(false, Some(IO_REPARSE_TAG_SYMLINK)).unwrap().contains("symbolic link"));
        assert!(link_reason(true, Some(IO_REPARSE_TAG_SYMLINK)).is_some());
        assert!(link_reason(true, Some(IO_REPARSE_TAG_MOUNT_POINT)).unwrap().contains("junction"));
        assert!(link_reason(true, None).unwrap().contains("symbolic link"), "Unix symlink");
        assert_eq!(link_reason(false, None), None, "plain file or folder");
    }

    #[test]
    fn cloud_and_other_reparse_points_are_ordinary_entries() {
        for tag in [
            0x9000_001A, // IO_REPARSE_TAG_CLOUD (OneDrive placeholder, file or folder)
            0x9000_601A, // IO_REPARSE_TAG_CLOUD_6
            0x9000_F01A, // IO_REPARSE_TAG_CLOUD_F
            0x8000_0013, // IO_REPARSE_TAG_DEDUP
            0x8000_0017, // IO_REPARSE_TAG_WOF (CompactOS)
            0x8000_001B, // IO_REPARSE_TAG_APPEXECLINK
            0x8000_0023, // IO_REPARSE_TAG_AF_UNIX
            0x9000_001C, // IO_REPARSE_TAG_PROJFS
        ] {
            assert_eq!(link_reason(false, Some(tag)), None, "tag 0x{tag:08X}");
        }
    }

    #[test]
    fn other_name_surrogates_are_not_walked() {
        // IO_REPARSE_TAG_LX_SYMLINK (WSL) and IO_REPARSE_TAG_WCI_LINK: std
        // reports them as symlinks, so they are skipped with their tag.
        for tag in [0xA000_001D, 0xA000_0027] {
            let r = link_reason(true, Some(tag)).unwrap();
            assert!(r.contains(&format!("0x{tag:08X}")), "{r}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn entry_link_reads_the_entry_not_its_target() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("f"), b"x").unwrap();
        std::fs::create_dir(t.path().join("d")).unwrap();
        std::os::unix::fs::symlink(t.path().join("f"), t.path().join("lf")).unwrap();
        std::os::unix::fs::symlink(t.path().join("d"), t.path().join("ld")).unwrap();
        let check = |n: &str| {
            let p = t.path().join(n);
            entry_link(&p, &std::fs::symlink_metadata(&p).unwrap()).unwrap()
        };
        assert_eq!(check("f"), None);
        assert_eq!(check("d"), None);
        assert!(check("lf").is_some());
        assert!(check("ld").is_some());
    }
}
