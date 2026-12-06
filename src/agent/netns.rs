//! placeholder
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Config {}
pub fn up(
    _paths: &crate::paths::Paths,
    table: &super::Table,
    session: &str,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        table.netns.is_some(),
        "RUN_AS_UNPREPARED: no per-session network (H9)"
    );
    Ok(format!("ssn-{session}"))
}
