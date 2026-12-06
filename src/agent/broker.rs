//! placeholder
pub fn client(_args: &[String]) -> Option<i32> {
    None
}
pub fn dir(paths: &crate::paths::Paths) -> std::path::PathBuf {
    paths.runtime.join("agent").join("broker")
}
pub fn socket(paths: &crate::paths::Paths) -> std::path::PathBuf {
    dir(paths).join("control.sock")
}
