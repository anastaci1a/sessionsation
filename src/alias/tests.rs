mod gate;
mod path_tests;
mod runtime;
mod unit;

#[test]
fn same_inode_needs_both_names_to_follow_to_one_object() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    std::fs::write(&a, "x").unwrap();
    std::fs::write(&b, "x").unwrap();
    std::os::unix::fs::symlink(&a, dir.path().join("link")).unwrap();
    assert!(super::same_inode(&a, &dir.path().join("link")));
    assert!(!super::same_inode(&a, &b));
    assert!(!super::same_inode(&a, &dir.path().join("missing")));
}
