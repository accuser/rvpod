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
    let Ok(status) = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .args([&source, &target])
        .arg(mode)
        .args(args)
        .status()
    else {
        eprintln!("skipping: no python3");
        return None;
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

/// `--env NAME=VALUE`: added, or replacing the image's variable of that name,
/// and the command left as it was when there are no arguments.
#[test]
fn environment_is_added_or_replaced_and_the_command_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (source, target, script) = (
        dir.path().join("in.json"),
        dir.path().join("out.json"),
        dir.path().join("args.py"),
    );
    std::fs::write(
        &source,
        r#"{"process": {"args": ["python3"], "env": ["PATH=/bin", "A=1"]}}"#,
    )
    .unwrap();
    std::fs::write(&script, script_python()).unwrap();
    let Ok(status) = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .args([&source, &target])
        .arg("cmd")
        .env("RVPOD_ENV", "A=2\nB=x=y\n")
        .status()
    else {
        eprintln!("skipping: no python3");
        return;
    };
    assert!(status.success());
    let out: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(target).unwrap()).unwrap();
    assert_eq!(out["process"]["args"], serde_json::json!(["python3"]));
    assert_eq!(
        out["process"]["env"],
        serde_json::json!(["PATH=/bin", "A=2", "B=x=y"])
    );
}

/// What the script refuses before it touches a mount, which is all of this
/// runs on the host: an environment name that is not letters, digits and
/// underscores (the shell's glob only checks how it starts), and
/// `--entrypoint` with nothing to run. The exit status is `usage`'s.
#[test]
fn bad_arguments_are_refused_before_anything_is_mounted() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guest/image-bundle");
    let status = |args: &[&str]| {
        Command::new("sh")
            .arg(&script)
            .args(args)
            .output()
            .ok()
            .map(|o| {
                (
                    o.status.code(),
                    String::from_utf8_lossy(&o.stderr).into_owned(),
                )
            })
    };
    for bad in ["A B=1", "A-B=1", "A.B=1", "1A", "=x", "A;B=1"] {
        let Some((code, said)) = status(&["--env", bad]) else {
            eprintln!("skipping: no sh");
            return;
        };
        assert_eq!(code, Some(64), "--env {bad:?}: {said}");
    }
    let (code, said) = status(&["--entrypoint"]).unwrap();
    assert_eq!(code, Some(64), "{said}");
    assert!(said.contains("--entrypoint needs a command"), "{said}");
    // A good name goes on to the next check, which is for the device.
    let (code, said) = status(&["/dev/does-not-exist", "--env", "A_b1=x y"]).unwrap();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("is not a block device"), "{said}");
}
