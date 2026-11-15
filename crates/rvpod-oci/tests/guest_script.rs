//! The part of the guest's `rvpod-image-bundle` that makes the command line,
//! run on the host against a `config.json` from `config_json`: arguments
//! replace the image's Cmd and keep its Entrypoint, as `docker run` does,
//! unless `--entrypoint` says otherwise.
//!
//! The script's other work (mounts) needs the guest; the boot test in
//! `rvpod-machine` covers it. Skips when there is no `python3`.
#![cfg(not(target_family = "wasm"))]

use std::path::PathBuf;
use std::process::Command;

use rvpod_oci::Tree;
use rvpod_oci::manifest::ImageConfig;
use rvpod_oci::runtime::{Limits, config_json};

/// The Python in the script's `<< 'PY'` here-document.
fn script_python() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guest/image-bundle");
    let text = std::fs::read_to_string(path).unwrap();
    let start = text.find("<< 'PY'\n").expect("the script has its Python") + "<< 'PY'\n".len();
    let end = start + text[start..].find("\nPY\n").expect("the Python ends");
    text[start..end].to_owned()
}

fn run(config: &str, mode: &str, args: &[&str]) -> Option<Vec<String>> {
    let dir = tempfile::tempdir().unwrap();
    let (source, target, script) = (
        dir.path().join("in.json"),
        dir.path().join("out.json"),
        dir.path().join("args.py"),
    );
    std::fs::write(&source, config).unwrap();
    std::fs::write(&script, script_python()).unwrap();
    let status = match Command::new("python3")
        .arg("-I")
        .arg(&script)
        .args([&source, &target])
        .arg(mode)
        .args(args)
        .status()
    {
        Ok(status) => status,
        Err(_) => {
            eprintln!("skipping: no python3");
            return None;
        }
    };
    assert!(status.success());
    let out: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(target).unwrap()).unwrap();
    Some(
        out["process"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect(),
    )
}

#[test]
fn arguments_replace_the_cmd_and_keep_the_entrypoint() {
    let image = ImageConfig::parse(
        br#"{"architecture": "riscv64", "os": "linux",
             "config": {"Entrypoint": ["/entry.sh", "--flag"], "Cmd": ["serve"]}}"#,
    )
    .unwrap();
    let config = config_json(&image, &Tree::default(), "app", &Limits::default()).unwrap();
    let config = config.to_string();
    let Some(args) = run(&config, "cmd", &["--port", "80"]) else {
        return;
    };
    assert_eq!(args, ["/entry.sh", "--flag", "--port", "80"]);
    // `--entrypoint`: the arguments are the whole command.
    assert_eq!(
        run(&config, "entrypoint", &["sh", "-c", "echo"]).unwrap(),
        ["sh", "-c", "echo"]
    );
}

#[test]
fn an_image_without_an_entrypoint_runs_just_the_arguments() {
    let image = ImageConfig::parse(
        br#"{"architecture": "riscv64", "os": "linux", "config": {"Cmd": ["python3"]}}"#,
    )
    .unwrap();
    let config = config_json(&image, &Tree::default(), "app", &Limits::default())
        .unwrap()
        .to_string();
    let Some(args) = run(&config, "cmd", &["python3", "-c", "print(6*7)"]) else {
        return;
    };
    assert_eq!(args, ["python3", "-c", "print(6*7)"]);
    // A disk from before the annotations had no Entrypoint to keep.
    let old = r#"{"process": {"args": ["python3"]}}"#;
    assert_eq!(run(old, "cmd", &["sh"]).unwrap(), ["sh"]);
}
