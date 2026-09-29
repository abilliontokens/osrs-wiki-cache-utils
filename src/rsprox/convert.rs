//! `.bin` → `.txt` transcription via the rsprox proxy jar's
//! `TranscribeCommand` (byte-identical to live output, so `rsprox_search` /
//! `rsprox_read` / `rsprox_ticks` work on the result).

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};

use super::index::{Located, absolutize, newest_by_mtime, walk_files};
use super::transcript::{
    Capture, evict_cached, list_captures, resolve_named, resolve_path_arg, summarize_transcript,
};
use super::{Rsprox, RsproxConvertOutput, describe_size, env_path, home_dir, same_path};

/// How long a transcription may run before it is killed.
const CONVERT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Chars of child output kept on failure.
const OUTPUT_TAIL: usize = 1200;
/// Grace period for the output-drain threads after the child exits.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Proxy-jar discovery walk depth under `~/Projects`.
const JAR_WALK_DEPTH: usize = 7;

/// Transcribes a `.bin` packet recording into the searchable `.txt`
/// transcript.
///
/// The CLI always writes the transcript next to the `.bin`; when
/// `output_dir` names a folder the finished `.txt` is moved there instead
/// (directories are created as needed), which is how a folder of downloaded
/// database dumps is converted into a separate transcript folder. Skips when
/// the `.txt` is already newer than the `.bin` unless `force` is set.
pub(crate) fn convert(
    tool: &Rsprox,
    capture: Option<&str>,
    force: bool,
    output_dir: Option<&str>,
) -> Result<RsproxConvertOutput> {
    let bin = match resolve_path_arg(capture, "bin")? {
        Some(bin) => bin,
        None => {
            let binaries = list_captures(&tool.binary_dir, "bin");
            resolve_named(capture, binaries, &tool.binary_dir, "binaries")?
        }
    };
    let sibling = bin.file.with_file_name(format!("{}.txt", bin.name));
    let destination = match output_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        Some(dir) => absolutize(Path::new(dir)).join(format!("{}.txt", bin.name)),
        None => sibling.clone(),
    };
    let moved = !same_path(&destination, &absolutize(&sibling));

    let bin_ms = mtime_millis(&bin.file);
    let dest_ms = mtime_millis(&destination);
    if !force && dest_ms.is_some_and(|dest| bin_ms.is_none_or(|bin| dest >= bin)) {
        let size_bytes = destination
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        return Ok(RsproxConvertOutput {
            capture: bin.name.clone(),
            bin: bin.file.to_string_lossy().into_owned(),
            transcript: destination.to_string_lossy().into_owned(),
            skipped: true,
            size_bytes,
            size: describe_size(size_bytes),
            version: None,
            world: None,
            packets: 0,
            lines: 0,
            note: format!(
                "'{}.txt' is already up to date with the .bin (newer mtime) in '{}'. Pass force=true to re-transcribe anyway.",
                bin.name,
                parent_display(&destination),
            ),
        });
    }

    // The CLI always writes the transcript next to the .bin, and convert
    // then moves it to `output_dir`. An existing sibling would be overwritten
    // by the fresh transcription and then carried out of its own folder,
    // destroying a transcript the caller never named. Downloaded .bin dumps
    // have no sibling, so bulk conversion is untouched.
    if moved && sibling.is_file() {
        bail!(
            "'{}.txt' already exists beside the .bin in '{}'. Transcribing writes there first and then moves the result to '{}', which would destroy it. Convert a copy of the .bin in a scratch folder, or drop output_dir to refresh the transcript in place.",
            bin.name,
            parent_display(&sibling),
            parent_display(&destination),
        );
    }

    let jar = jar_location(tool).ok_or_else(|| {
        anyhow::anyhow!(
            "RSProx proxy jar not found. Build it (scripts/build-rsprox.sh in the seedpatch checkout) or point the RSPROX_JAR environment variable (--rsprox-jar) at rsprox-proxy-*-all.jar."
        )
    })?;
    // The rsprox CLI resolves -name against <user.home>/.rsprox/binary; a
    // capture under the rsprox home is passed relative to that, while an
    // absolute path is returned as-is, so out-of-home .bin files are passed
    // through absolutely.
    let absolute_bin = absolutize(&bin.file);
    let name_arg = match relative_join(
        &absolute_bin.to_string_lossy(),
        &absolutize(&tool.binary_dir).to_string_lossy(),
    ) {
        Some(relative) => relative,
        None => absolute_bin.to_string_lossy().into_owned(),
    };
    let name_arg = name_arg
        .strip_suffix(".bin")
        .unwrap_or(&name_arg)
        .to_string();

    run_transcription(tool, &bin, &name_arg, &jar)?;

    // The CLI always writes next to the .bin; relocate when a separate
    // output dir was asked for.
    if moved {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create '{}'", parent.display()))?;
        }
        move_file(&sibling, &destination)?;
    }
    evict_cached(tool, &sibling);
    evict_cached(tool, &destination);

    let summary = summarize_transcript(&destination)?;
    let size_bytes = destination
        .metadata()
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    Ok(RsproxConvertOutput {
        capture: bin.name.clone(),
        bin: bin.file.to_string_lossy().into_owned(),
        transcript: destination.to_string_lossy().into_owned(),
        skipped: false,
        size_bytes,
        size: describe_size(size_bytes),
        version: summary.version,
        world: summary.world,
        packets: summary.packets,
        lines: summary.lines,
        note: format!(
            "Transcribed '{}.bin' -> '{}'. Searchable now via rsprox_search / rsprox_read / rsprox_ticks (pass the .txt path as 'capture').",
            bin.name,
            destination.display(),
        ),
    })
}

/// Java launcher: `JAVA_HOME/bin/java` when set (mirroring how the Kotlin
/// tool reuses its own runtime), else `java` from `PATH`.
fn java_bin() -> PathBuf {
    std::env::var_os("JAVA_HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join("bin").join("java"))
        .unwrap_or_else(|| PathBuf::from("java"))
}

/// Runs `java … TranscribeCommandKt -name <name_arg>` with the rsprox home's
/// parent as `user.home` — the CLI derives its config from
/// `<user.home>/.rsprox`, so this is a no-op for the default `~/.rsprox`.
/// Waits up to ten minutes, then checks the sibling transcript appeared.
fn run_transcription(tool: &Rsprox, bin: &Capture, name_arg: &str, jar: &Path) -> Result<()> {
    let home_parent = absolutize(&tool.home)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| tool.home.clone());
    let jar_abs = absolutize(jar);

    let mut child = Command::new(java_bin())
        .arg(format!("-Duser.home={}", home_parent.display()))
        .arg("-cp")
        .arg(&jar_abs)
        .arg("net.rsprox.proxy.cli.TranscribeCommandKt")
        .arg("-name")
        .arg(name_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot launch java to transcribe '{}'", bin.name))?;

    // Drain both pipes concurrently so a chatty transcription cannot fill a
    // pipe buffer and deadlock the child before it is waited on. (Kotlin
    // merges both streams; concatenation here only affects failure-tail
    // ordering.)
    let output = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut handles = Vec::new();
    for stream in [
        child.stdout.take().map(drainable_stdout),
        child.stderr.take().map(drainable_stderr),
    ] {
        let output = Arc::clone(&output);
        if let Some(stream) = stream {
            handles.push(std::thread::spawn(move || drain_stream(stream, output)));
        }
    }

    let start = Instant::now();
    let status = loop {
        match child.try_wait().context("cannot wait for transcription")? {
            Some(status) => break status,
            None => {
                if start.elapsed() >= CONVERT_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!(
                        "Transcription of '{}' timed out after {} minutes.",
                        bin.name,
                        CONVERT_TIMEOUT.as_secs() / 60,
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    // The pipes close once the child exits; give the drain threads a grace
    // period in case a grandchild holds them open, then use whatever arrived.
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    for handle in handles {
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let text = output
        .lock()
        .map(|output| String::from_utf8_lossy(&output).into_owned())
        .unwrap_or_default();

    let sibling = bin.file.with_file_name(format!("{}.txt", bin.name));
    let sibling_ms = mtime_millis(&sibling);
    // A sibling that predates this run means nothing was produced — except
    // when the transcript is the destination, where only a stale mtime
    // proves it.
    let produced_nothing = sibling_ms.is_none();
    if status.success() && !produced_nothing {
        return Ok(());
    }
    let code = status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "signal".to_string());
    let tail: String = text
        .trim()
        .chars()
        .rev()
        .take(OUTPUT_TAIL)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    bail!(
        "Transcription of '{}' failed (exit={code}).\n{tail}",
        bin.name
    );
}

/// `mv`, falling back to copy+remove across filesystems/devices.
fn move_file(sibling: &Path, destination: &Path) -> Result<()> {
    if std::fs::rename(sibling, destination).is_ok() {
        return Ok(());
    }
    std::fs::copy(sibling, destination).with_context(|| {
        format!(
            "cannot move '{}' to '{}'",
            sibling.display(),
            destination.display()
        )
    })?;
    std::fs::remove_file(sibling)
        .with_context(|| format!("cannot remove '{}'", sibling.display()))?;
    Ok(())
}

/// Reads one child pipe to EOF, appending to the shared failure-tail
/// buffer. Separate threads per pipe keep a chatty transcription from
/// filling a pipe buffer and deadlocking the child.
fn drain_stream(mut stream: Drainable, output: Arc<Mutex<Vec<u8>>>) {
    use std::io::Read;
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if let Ok(mut output) = output.lock() {
                    output.extend_from_slice(&chunk[..read]);
                }
            }
            Err(_) => break,
        }
    }
}

enum Drainable {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

impl std::io::Read for Drainable {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Drainable::Out(stream) => stream.read(buf),
            Drainable::Err(stream) => stream.read(buf),
        }
    }
}

fn drainable_stdout(stream: std::process::ChildStdout) -> Drainable {
    Drainable::Out(stream)
}

fn drainable_stderr(stream: std::process::ChildStderr) -> Drainable {
    Drainable::Err(stream)
}

/// Locates the rsprox proxy shadowJar needed for bin→txt transcription:
/// explicit path first, then `RSPROX_JAR`, then a bounded search under
/// `~/Projects` for `rsprox-proxy-*-all.jar` (newest build wins).
pub(crate) fn jar_location(tool: &Rsprox) -> Option<PathBuf> {
    match tool.jar_location() {
        Located::Fixed(path) => path,
        Located::Detect => {
            if let Some(path) = env_path("RSPROX_JAR") {
                return Some(path);
            }
            let projects = home_dir().join("Projects");
            if !projects.is_dir() {
                return None;
            }
            let jars = walk_files(&projects, JAR_WALK_DEPTH, |path| {
                path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    name.starts_with("rsprox-proxy-") && name.ends_with("-all.jar")
                })
            });
            newest_by_mtime(&jars)
        }
    }
}

/// Strips `dir` off the front of `path` (component-wise, case-insensitive on
/// Windows), returning the remainder joined with the platform separator.
fn relative_join(path: &str, dir: &str) -> Option<String> {
    let path_parts: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let dir_parts: Vec<&str> = dir
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if path_parts.len() < dir_parts.len() {
        return None;
    }
    let prefix_matches = path_parts
        .iter()
        .zip(&dir_parts)
        .all(|(left, right)| components_eq(left, right));
    if !prefix_matches {
        return None;
    }
    Some(path_parts[dir_parts.len()..].join(std::path::MAIN_SEPARATOR_STR))
}

/// Path-component equality: case-insensitive on Windows, exact elsewhere.
fn components_eq(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn parent_display(path: &Path) -> String {
    path.parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn mtime_millis(path: &Path) -> Option<i64> {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsprox::transcript::MAX_CAPTURE_BYTES;
    use std::fs;
    use tempfile::TempDir;

    struct Home {
        _dir: TempDir,
        path: PathBuf,
    }

    fn new_home() -> Home {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().to_path_buf();
        fs::create_dir_all(path.join("binary").join("Old School RuneScape")).expect("binary dir");
        Home { _dir: dir, path }
    }

    fn tool_for(home: &Home) -> Rsprox {
        Rsprox::with_parts(
            home.path.clone(),
            Located::Fixed(None),
            Located::Fixed(None),
            MAX_CAPTURE_BYTES,
        )
    }

    fn write_bin(home: &Home, name: &str) -> PathBuf {
        let bin = home
            .path
            .join("binary")
            .join("Old School RuneScape")
            .join(format!("{name}.bin"));
        fs::write(&bin, "fake binary").expect("write bin");
        bin
    }

    fn age(path: &Path, seconds_ago: u64) {
        let past = SystemTime::now() - Duration::from_secs(seconds_ago);
        let handle = fs::OpenOptions::new().write(true).open(path).expect("open");
        handle.set_modified(past).expect("mtime");
    }

    #[test]
    fn convert_skips_when_txt_is_newer_than_bin() {
        let home = new_home();
        fs::write(
            home.path
                .join("binary")
                .join("Old School RuneScape")
                .join("cap.txt"),
            "[0]\n    [varbit] id=busy (12393), old=0, new=1",
        )
        .expect("write txt");
        let bin = write_bin(&home, "cap");
        age(&bin, 60);
        let tool = tool_for(&home);

        let output = tool.convert(Some("cap"), false, None).expect("convert");
        assert!(output.skipped);
        assert!(
            output.note.contains("already up to date"),
            "{}",
            output.note
        );
    }

    #[test]
    fn convert_fails_clearly_without_the_proxy_jar() {
        let home = new_home();
        write_bin(&home, "cap");
        let tool = tool_for(&home);

        let error = tool.convert(Some("cap"), true, None).expect_err("no jar");
        let message = error.to_string();
        assert!(message.contains("RSProx proxy jar not found"), "{message}");
        assert!(message.contains("RSPROX_JAR"), "{message}");
    }

    #[test]
    fn convert_path_arg_skips_when_sibling_txt_is_newer() {
        let outside = TempDir::new().expect("tempdir");
        fs::write(
            outside.path().join("cap.txt"),
            "[0]\n    [varbit] id=busy (12393), old=0, new=1",
        )
        .expect("write txt");
        let bin = outside.path().join("cap.bin");
        fs::write(&bin, "fake binary").expect("write bin");
        age(&bin, 60);
        let home = new_home();
        let tool = tool_for(&home);

        let output = tool
            .convert(Some(&bin.to_string_lossy()), false, None)
            .expect("convert");
        assert!(output.skipped);
        assert!(
            output.note.contains("already up to date"),
            "{}",
            output.note
        );
    }

    #[test]
    fn convert_path_arg_without_sibling_txt_reaches_the_jar_lookup() {
        let outside = TempDir::new().expect("tempdir");
        let bin = outside.path().join("cap.bin");
        fs::write(&bin, "fake binary").expect("write bin");
        let home = new_home();
        let tool = tool_for(&home);

        let error = tool
            .convert(Some(&bin.to_string_lossy()), true, None)
            .expect_err("no jar");
        assert!(
            error.to_string().contains("RSProx proxy jar not found"),
            "{error}"
        );
    }

    #[test]
    fn convert_output_dir_skip_checks_the_destination_not_the_sibling() {
        let outside = TempDir::new().expect("tempdir");
        let output_dir = outside.path().join("output");
        fs::create_dir_all(&output_dir).expect("output dir");
        fs::write(
            output_dir.join("cap.txt"),
            "[0]\n    [varbit] id=busy (12393), old=0, new=1",
        )
        .expect("write txt");
        let bin = outside.path().join("cap.bin");
        fs::write(&bin, "fake binary").expect("write bin");
        age(&bin, 60);
        let home = new_home();
        let tool = tool_for(&home);

        let output = tool
            .convert(
                Some(&bin.to_string_lossy()),
                false,
                Some(&output_dir.to_string_lossy()),
            )
            .expect("convert");
        assert!(output.skipped);
        assert!(
            output.note.contains("already up to date"),
            "{}",
            output.note
        );
        assert!(
            output
                .transcript
                .contains(&output_dir.to_string_lossy().into_owned()),
            "{}",
            output.transcript
        );
    }

    #[test]
    fn convert_refuses_an_output_dir_that_would_carry_off_a_sibling() {
        let outside = TempDir::new().expect("tempdir");
        let output_dir = outside.path().join("output");
        let bin = outside.path().join("cap.bin");
        fs::write(&bin, "fake binary").expect("write bin");
        // Transcribing writes beside the .bin, so this file would be
        // overwritten and then moved away — the exact combination that
        // destroyed a live transcript.
        fs::write(
            outside.path().join("cap.txt"),
            "[0]\n    [varbit] id=busy (12393), old=0, new=1",
        )
        .expect("write txt");
        let home = new_home();
        let tool = tool_for(&home);

        // force is irrelevant here, and that is the point: the skip above
        // reads the *destination's* mtime, and a fresh output dir has none,
        // so the unforced path is just as destructive. Pinning both stops
        // anyone narrowing the guard to force-only.
        for force in [false, true] {
            let error = tool
                .convert(
                    Some(&bin.to_string_lossy()),
                    force,
                    Some(&output_dir.to_string_lossy()),
                )
                .expect_err("refused");
            let message = error.to_string();
            assert!(
                message.contains("already exists beside the .bin"),
                "{message}"
            );
            assert!(message.contains("scratch folder"), "{message}");
        }
    }

    #[test]
    fn convert_allows_an_output_dir_when_no_sibling_exists() {
        let outside = TempDir::new().expect("tempdir");
        let output_dir = outside.path().join("output");
        let bin = outside.path().join("cap.bin");
        fs::write(&bin, "fake binary").expect("write bin");
        let home = new_home();
        let tool = tool_for(&home);

        // The documented bulk workflow: downloaded .bin dumps carry no
        // sibling transcripts, so the guard must not fire and the call
        // proceeds to the jar lookup.
        let error = tool
            .convert(
                Some(&bin.to_string_lossy()),
                true,
                Some(&output_dir.to_string_lossy()),
            )
            .expect_err("no jar");
        assert!(
            error.to_string().contains("RSProx proxy jar not found"),
            "{error}"
        );
    }

    #[test]
    fn relative_join_is_case_insensitive_on_windows_only() {
        let relative = relative_join(
            "C:/Users/james/.rsprox/binary/game/cap.bin",
            "C:/Users/james/.rsprox/binary",
        );
        assert_eq!(
            relative
                .map(|relative| relative.replace('\\', "/"))
                .as_deref(),
            Some("game/cap.bin")
        );
        assert_eq!(
            relative_join("/other/cap.bin", "/home/.rsprox/binary"),
            None
        );
    }
}
