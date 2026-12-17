//! SteamCMD stub for the 10k-line log acceptance run.
//!
//! Point `steamcmdPath` in the isolated settings at this binary. It parses the
//! runscript the application generates, streams 10k lines at a controlled rate,
//! writes a valid App manifest so the staged install is accepted, and exits 0.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_LINES: u32 = 10_000;
const DEFAULT_LINE_PERIOD: Duration = Duration::from_millis(2);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let script = args
        .iter()
        .position(|a| a == "+runscript")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .expect("missing +runscript argument");
    let text = fs::read_to_string(&script).expect("read runscript");
    let mut install_dir = None;
    let mut app_id = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("force_install_dir") {
            install_dir = Some(PathBuf::from(rest.trim().trim_matches('"')));
        }
        if let Some(rest) = line.strip_prefix("app_update") {
            if let Some(id) = rest.split_whitespace().next() {
                app_id = id.parse::<u32>().ok();
            }
        }
    }
    let install_dir = install_dir.expect("missing force_install_dir");
    let app_id = app_id.expect("missing app_update");

    let lines = std::env::var("FAKE_STEAMCMD_LINES")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(DEFAULT_LINES);
    let line_period = std::env::var("FAKE_STEAMCMD_LINE_PERIOD_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_LINE_PERIOD);
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(64 * 1024, stdout.lock());
    // Rejection mode: mimic what SteamCMD prints when an anonymous login has
    // no license for the App, then exit non-zero without writing a manifest.
    if std::env::var("FAKE_STEAMCMD_ANONYMOUS_REJECTED").is_ok() {
        writeln!(out, "Connecting anonymously to Steam Public...OK").expect("write stdout");
        writeln!(out, "app_update {app_id} validate").expect("write stdout");
        writeln!(
            out,
            "ERROR! Failed to install app '{app_id}' (No subscription)"
        )
        .expect("write stdout");
        out.flush().expect("flush stdout");
        std::process::exit(3);
    }
    let start = Instant::now();
    for i in 1..=lines {
        writeln!(
            out,
            "[stub] line {i:05}/{lines} streaming output for the UI log pipeline"
        )
        .expect("write stdout");
        if i % 25 == 0 {
            out.flush().expect("flush stdout");
        }
        let next = start + line_period * i;
        let now = Instant::now();
        if next > now {
            let remaining = next - now;
            if remaining > Duration::from_millis(15) {
                thread::sleep(remaining - Duration::from_millis(14));
            }
            while Instant::now() < next {
                std::hint::spin_loop();
            }
        }
    }
    out.flush().expect("flush stdout");
    writeln!(out, "Success! App '{app_id}' fully installed.").expect("write stdout");

    let steamapps = install_dir.join("steamapps");
    fs::create_dir_all(&steamapps).expect("create steamapps");
    fs::write(
        steamapps.join(format!("appmanifest_{app_id}.acf")),
        format!(
            "\"AppState\"\n{{\n\t\"appid\"\t\"{app_id}\"\n\t\"installdir\"\t\"stub-server\"\n\t\"SizeOnDisk\"\t\"1048576\"\n\t\"StateFlags\"\t\"4\"\n}}\n"
        ),
    )
    .expect("write appmanifest");
}
