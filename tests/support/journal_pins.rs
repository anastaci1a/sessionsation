// Per-kind journal pins, `include!`d into each journal kind's own unit tests (no module of its
// own, so each kind's private readers, writers and record types stay reachable).
//
// Every kind pins two files under `tests/fixtures/journal-kinds/`:
// - `<kind>.json`: the exact bytes today's writer produces for one fixed record (pretty or
//   compact, field order, omitted fields). The save stamp (`updated_at`) is put back to
//   `PIN_AT`. Each test also reads these bytes back with today's reader (a record written by
//   the previous release is readable) and writes them again unchanged.
// - `<kind>.txt`: one `key: value` line per pinned fact: file and sidecar names, the id,
//   missing and unreadable record errors (`{error:#}`, the text `main.rs` prints as the
//   envelope message), the oldest layout still read, the listing policy and two workers on
//   one record.
//
// Recorded once with `SESSIONSATION_GOLDEN_RECORD=1` (never under CI), like `cli_golden`.

/// Fixed ids of every pinned record (list order tests use all three).
#[allow(dead_code)]
const PIN_ID: &str = "0f0f0f0f-0000-4000-8000-0000000000a1";
#[allow(dead_code)]
const PIN_ID2: &str = "0f0f0f0f-0000-4000-8000-0000000000a2";
#[allow(dead_code)]
const PIN_ID3: &str = "0f0f0f0f-0000-4000-8000-0000000000a3";
/// The save stamp written back into stamping writers' bytes.
#[allow(dead_code)]
const PIN_AT: i64 = 1_700_000_100;
/// A record cut short mid-write (what a torn or foreign file looks like to a reader).
#[allow(dead_code)]
const PIN_CORRUPT: &[u8] = b"{\"schema_version\":1,";

/// A disposable data root.
#[allow(dead_code)]
fn pin_root() -> (tempfile::TempDir, crate::paths::Paths) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = crate::paths::Paths::new(Some(tmp.path().join("state"))).unwrap();
    (tmp, paths)
}

/// Compare `actual` with `tests/fixtures/journal-kinds/<name>` byte for byte.
#[allow(dead_code)]
fn pinned(name: &str, actual: &[u8]) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/journal-kinds")
        .join(name);
    let record = std::env::var_os("SESSIONSATION_GOLDEN_RECORD").is_some_and(|v| v == "1");
    assert!(
        !(record && std::env::var_os("CI").is_some()),
        "SESSIONSATION_GOLDEN_RECORD is set under CI: pins are recorded by hand only"
    );
    if record {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(
        expected == actual,
        "{} changed:\n--- pinned\n{}\n--- now\n{}",
        path.display(),
        String::from_utf8_lossy(&expected),
        String::from_utf8_lossy(actual)
    );
}
/// The pinned bytes of `name`, as a previous release left them on disk.
#[allow(dead_code)]
fn pinned_bytes(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/journal-kinds")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Writer bytes with the top-level save stamp (`updated_at`) put back to [`PIN_AT`], in the
/// writer's own spelling (`"updated_at": N` pretty, `"updated_at":N` compact).
#[allow(dead_code)]
fn unstamp(bytes: &[u8]) -> Vec<u8> {
    let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
    let Some(at) = value["updated_at"].as_i64() else {
        return bytes.to_vec();
    };
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let text = text
        .replacen(
            &format!("\"updated_at\": {at}\n"),
            &format!("\"updated_at\": {PIN_AT}\n"),
            1,
        )
        .replacen(
            &format!("\"updated_at\":{at},"),
            &format!("\"updated_at\":{PIN_AT},"),
            1,
        )
        .replacen(
            &format!("\"updated_at\":{at}}}"),
            &format!("\"updated_at\":{PIN_AT}}}"),
            1,
        )
        .replacen(
            &format!("\"updated_at\": {at},\n"),
            &format!("\"updated_at\": {PIN_AT},\n"),
            1,
        );
    text.into_bytes()
}

/// `pretty` or `compact`: how the writer spells JSON.
#[allow(dead_code)]
fn pin_style(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"{\n  \"") {
        "pretty"
    } else if bytes.starts_with(b"{\"") && !bytes.contains(&b'\n') {
        "compact"
    } else {
        "other"
    }
}

/// `ok`, or `{error:#}` with the data root spelled `<root>`.
#[allow(dead_code)]
fn pin_err<T>(root: &std::path::Path, result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(e) => format!("{e:#}").replace(&root.display().to_string(), "<root>"),
    }
}

/// The sorted entry names of `dir` (`-` when it does not exist).
#[allow(dead_code)]
fn pin_names(dir: &std::path::Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return "-".into();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.join(" ")
}

/// Beside listed records: an unreadable record, a worker lock and log, a non-JSON file, a
/// leftover atomic-write temporary and a non-UUID JSON file.
#[allow(dead_code)]
fn pin_listing_noise(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    std::fs::write(dir.join(format!("{PIN_ID}.worker.lock")), b"").unwrap();
    std::fs::write(dir.join(format!("{PIN_ID}.worker.log")), b"started\n").unwrap();
    std::fs::write(dir.join("notes.txt"), b"x").unwrap();
    std::fs::write(dir.join(format!(".{PIN_ID2}.json.tmp")), b"{").unwrap();
}

/// Two workers on one record: the first holds `lock` (an exclusive `flock`), the second tries
/// from another open file. Returns the second's outcome and the liveness probe while held and
/// after release.
#[allow(dead_code)]
fn pin_two_workers(lock: &std::path::Path) -> String {
    use fs2::FileExt;
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let first = crate::paths::lock_file(lock).unwrap();
    first.try_lock_exclusive().unwrap();
    let second = crate::paths::lock_file(lock).unwrap();
    let outcome = match second.try_lock_exclusive() {
        Ok(()) => "acquired".to_owned(),
        Err(e) => format!("{:?}", e.kind()),
    };
    let held = crate::background::worker_stopped(lock).unwrap();
    drop(first);
    let after = crate::background::worker_stopped(lock).unwrap();
    format!("second try_lock {outcome}; stopped while held {held}; stopped after release {after}")
}

/// The `<kind>.txt` report.
#[allow(dead_code)]
#[derive(Default)]
struct Pins(String);
#[allow(dead_code)]
impl Pins {
    fn fact(&mut self, key: &str, value: impl std::fmt::Display) -> &mut Self {
        use std::fmt::Write;
        let _ = writeln!(self.0, "{key}: {value}");
        self
    }
    fn finish(&self, name: &str) {
        pinned(name, self.0.as_bytes());
    }
}

/// The whole pin set of a kind already on [`crate::record::Journal`]: `make(id, created_at)`
/// builds today's record (`updated_at` = [`PIN_AT`]); `oldest(id)` is the oldest layout still
/// read, and `describe` names the defaults it reads as.
#[allow(dead_code)]
fn pin_journal_kind<R: crate::record::Journal>(
    kind: &str,
    rel_dir: &str,
    make: impl Fn(&str, i64) -> R,
    oldest: impl Fn(&str) -> serde_json::Value,
    describe: impl Fn(&R) -> String,
) {
    let (_tmp, paths) = pin_root();
    let root = paths.root.clone();
    let dir = root.join(rel_dir);
    let mut pins = Pins::default();
    pins.fact("directory", rel_dir);
    let mut r = make(PIN_ID, 1_700_000_000);
    r.save(&paths).unwrap();
    let path = R::file(&paths, PIN_ID).unwrap();
    let written = std::fs::read(&path).unwrap();
    pins.fact("style", pin_style(&written));
    pins.fact("save stamps updated_at", R::STAMP_ON_SAVE);
    pinned(&format!("{kind}.json"), &unstamp(&written));
    std::fs::write(&path, pinned_bytes(&format!("{kind}.json"))).unwrap();
    let mut old = R::read(&paths, PIN_ID).unwrap();
    old.save(&paths).unwrap();
    assert_eq!(
        unstamp(&std::fs::read(&path).unwrap()),
        pinned_bytes(&format!("{kind}.json"))
    );
    pins.fact("file", path.strip_prefix(&root).unwrap().display());
    pins.fact(
        "worker lock",
        R::worker_lock(&paths, PIN_ID)
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy(),
    );
    pins.fact("directory lock", format!("{:?}", R::LOCK));
    pins.fact("names after save", pin_names(&dir));
    pins.fact("invalid id", pin_err(&root, R::file(&paths, "../x")));
    pins.fact(
        "invalid id (uppercase UUID)",
        pin_err(&root, R::file(&paths, &PIN_ID.to_uppercase())),
    );
    pins.fact("missing", pin_err(&root, R::read(&paths, PIN_ID2)));
    std::fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    pins.fact("corrupt", pin_err(&root, R::read(&paths, PIN_ID3)));
    std::fs::write(dir.join(format!("{PIN_ID3}.json")), b"{}").unwrap();
    pins.fact("wrong shape", pin_err(&root, R::read(&paths, PIN_ID3)));
    std::fs::remove_file(dir.join(format!("{PIN_ID3}.json"))).unwrap();
    std::fs::write(
        dir.join(format!("{PIN_ID2}.json")),
        serde_json::to_vec_pretty(&oldest(PIN_ID2)).unwrap(),
    )
    .unwrap();
    pins.fact(
        "oldest layout",
        match R::read(&paths, PIN_ID2) {
            Ok(o) => format!("reads; {}", describe(&o)),
            Err(e) => format!("REFUSED {e:#}"),
        },
    );
    std::fs::remove_file(dir.join(format!("{PIN_ID2}.json"))).unwrap();
    // Listing: two records written newest-created first, then the noise.
    for (id, created) in [(PIN_ID, 2), (PIN_ID2, 1)] {
        make(id, created).write(&paths).unwrap();
    }
    pins.fact("plain list", R::PLAIN_LIST);
    let ids = |l: Vec<R>| {
        l.iter()
            .map(|r| r.id()[34..].to_owned())
            .collect::<Vec<_>>()
            .join(",")
    };
    pins.fact("list (readable only)", ids(R::list(&paths).unwrap()));
    pin_listing_noise(&dir);
    pins.fact(
        "list (with an unreadable record)",
        match R::list(&paths) {
            Ok(l) => ids(l),
            Err(e) => format!("ERROR {e:#}"),
        },
    );
    let (_other, empty) = pin_root();
    pins.fact(
        "list of a root without the directory",
        format!("{:?}", R::list(&empty).map(|l| l.len()).ok()),
    );
    pins.fact(
        "two workers",
        pin_two_workers(&R::worker_lock(&paths, PIN_ID).unwrap()),
    );
    pins.finish(&format!("{kind}.txt"));
}
