//! placeholder
use serde_json::Value;
pub fn exec(
    _paths: &crate::paths::Paths,
    _target: &str,
    _args: &[String],
) -> anyhow::Result<Value> {
    anyhow::bail!("RUNNER_UNPREPARED")
}
pub fn append(_paths: &crate::paths::Paths, _target: &str) -> anyhow::Result<Value> {
    anyhow::bail!("RUNNER_UNPREPARED")
}
