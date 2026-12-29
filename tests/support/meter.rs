//! The Claude meter tests' CLI helpers, shared by `claude_resets`, `meter_cycles`,
//! `usage_meter` and (`row` only) `codex_idle_meter`: `api` runs the binary against a data
//! root and fails if a fixture token reaches the output.
#![allow(dead_code)]
use crate::harness::binary;
use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Stdio},
};

pub fn api(root: &Path, args: &[&str]) -> (bool, Value) {
    let out = Command::new(binary())
        .arg("--data-dir")
        .arg(root)
        .arg("api")
        .args(args)
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !all.contains("FIXTURE"),
        "a token reached the output: {all}"
    );
    if out.status.success() {
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        (true, v["result"].clone())
    } else {
        let text = String::from_utf8_lossy(&out.stderr);
        let line = text
            .lines()
            .rev()
            .find(|l| l.starts_with('{'))
            .unwrap_or("");
        let v: Value = serde_json::from_str(line).unwrap_or_else(|_| panic!("{text}"));
        (false, v["error"].clone())
    }
}
pub fn ok(root: &Path, args: &[&str]) -> Value {
    let (ok, v) = api(root, args);
    assert!(ok, "{args:?}: {v}");
    v
}
/// RFC 3339 of Unix seconds, with a fraction (as the endpoint answers).
pub fn iso(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.271828+00:00",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}
pub fn row<'a>(v: &'a Value, id: &str) -> &'a Value {
    v["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account_id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {v}"))
}
