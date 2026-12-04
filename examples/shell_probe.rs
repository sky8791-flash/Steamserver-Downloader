//! Manual probe for the shell integration: `cargo run --offline --example shell_probe -- folder`
//!
//! It is kept out of the application binary on purpose. Use it when a "打开 /
//! 选择" button misbehaves: it reports exactly which call fails and with which
//! Windows error, without the GUI in the way.
//!
//! `cargo run --offline --release --example shell_probe -- open        D:\path`
//! `cargo run --offline --release --example shell_probe -- open-file   D:\path\app.log`
//! `cargo run --offline --release --example shell_probe -- context`

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "folder".into());
    let target = std::env::args().nth(2).map(std::path::PathBuf::from);
    match mode.as_str() {
        "open" => {
            let path = target.unwrap_or_else(std::env::temp_dir);
            println!(
                "open_folder({}) = {:?}",
                path.display(),
                steamserver_downloader::shell::open_folder(&path)
            );
        }
        // Uses the notepad fallback when the shell refuses the open.
        "open-file" => {
            let path = target.unwrap_or_else(|| std::env::temp_dir().join("probe.log"));
            println!(
                "open_file({}) = {:?}",
                path.display(),
                steamserver_downloader::shell::open_file(&path)
            );
        }
        "context" => {
            println!("context = {}", steamserver_downloader::shell::context());
        }
        "reveal" => {
            let path = target.unwrap_or_else(std::env::temp_dir);
            println!(
                "reveal_path({}) = {:?}",
                path.display(),
                steamserver_downloader::shell::reveal_path(&path)
            );
        }
        "file" => {
            let picked = steamserver_downloader::shell::pick_file("选择文件（探针）", None);
            println!("pick_file = {picked:?}");
        }
        _ => {
            let picked =
                steamserver_downloader::shell::pick_folder("选择目录（探针）", target.as_deref());
            println!("pick_folder = {picked:?}");
        }
    }
}
