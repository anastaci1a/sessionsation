use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn tree(root: &Path) {
    std::fs::create_dir_all(root.join("projects/-x/id/sub")).unwrap();
    std::fs::write(root.join("projects/-x/id.jsonl"), b"{\"a\":1}\n").unwrap();
    std::fs::write(root.join("projects/-x/id/sub/t.txt"), b"tool").unwrap();
    std::fs::write(root.join("projects/-x/id/run.sh"), b"#!/bin/sh").unwrap();
    let exec = PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(root.join("projects/-x/id/run.sh"), exec).unwrap();
}
fn packed(root: &Path, entries: &[&str]) -> Result<Vec<u8>> {
    let mut out = vec![];
    entries
        .iter()
        .try_for_each(|e| pack_into(root, e, &mut out))?;
    Ok(out)
}

#[test]
fn pack_then_unpack_round_trips_bytes_modes_and_rekeys() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    tree(a.path());
    let stream = packed(a.path(), &["projects/-x/id.jsonl", "projects/-x/id"]).unwrap();
    // Re-keyed on the way (the restore of a moved directory), then created in an empty home.
    let moved = rewrite(&stream, |p| Ok(p.replacen("-x", "-y", 1))).unwrap();
    unpack_into(b.path(), &moved[..]).unwrap();
    let read = |p: &str| std::fs::read(b.path().join(p)).unwrap();
    assert_eq!(read("projects/-y/id.jsonl"), b"{\"a\":1}\n");
    assert_eq!(read("projects/-y/id/sub/t.txt"), b"tool");
    let mode = |p: &str| {
        std::fs::metadata(b.path().join(p))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(
        (mode("projects/-y/id.jsonl"), mode("projects/-y/id/run.sh")),
        (0o600, 0o700)
    );
    assert_eq!(mode("projects/-y/id/sub"), 0o700);
    // Packed again under the new key it is the same stream as the re-keyed one.
    let again = packed(b.path(), &["projects/-y/id.jsonl", "projects/-y/id"]).unwrap();
    assert_eq!(again, moved);
    // Nothing is created over an existing target.
    let e = unpack_into(b.path(), &moved[..]).unwrap_err().to_string();
    assert!(e.starts_with("RESTORE_CONFLICT"), "{e}");
}

#[test]
fn pack_refuses_links_and_special_files_anywhere_and_unpack_never_follows_one() {
    let a = tempfile::tempdir().unwrap();
    tree(a.path());
    symlink("/etc/passwd", a.path().join("projects/-x/id/sub/link")).unwrap();
    let e = packed(a.path(), &["projects/-x/id"])
        .unwrap_err()
        .to_string();
    assert!(e.starts_with("HISTORY_SYMLINK"), "{e}");
    assert!(packed(a.path(), &["projects/-x/id/sub/link"]).is_err());
    std::fs::remove_file(a.path().join("projects/-x/id/sub/link")).unwrap();
    let fifo = std::ffi::CString::new(a.path().join("projects/-x/fifo").to_str().unwrap()).unwrap();
    // SAFETY: mkfifo on a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(packed(a.path(), &["projects/-x/fifo"]).is_err());
    // A parent that is a link is not a directory to create below.
    let stream = packed(a.path(), &["projects/-x/id.jsonl"]).unwrap();
    let b = tempfile::tempdir().unwrap();
    std::fs::create_dir(b.path().join("elsewhere")).unwrap();
    symlink(b.path().join("elsewhere"), b.path().join("projects")).unwrap();
    assert!(unpack_into(b.path(), &stream[..]).is_err());
    assert!(!b.path().join("elsewhere/-x").exists());
    // A path above the root, and a cut stream, are refused.
    let up = Rec {
        dir: false,
        rel: "../x".into(),
        mode: 0o600,
        len: 0,
    };
    assert!(unpack_into(b.path(), &up.head()[..]).is_err());
    assert!(unpack_into(b.path(), &stream[..stream.len() - 1]).is_err());
}
