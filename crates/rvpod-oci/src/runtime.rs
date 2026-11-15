//! crun's `config.json`, written from the image's configuration and
//! rvpod's policy for a container.
//!
//! This is the one place that policy lives: the terminal, the namespaces,
//! the mounts, the capabilities and the cgroup limits. `guest/bundle`, which
//! makes a bundle in the guest without an image, takes its limits from
//! `crun spec` and the same numbers by hand, and a test here fails if the two
//! drift apart.

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::manifest::ImageConfig;
use crate::tree::Tree;

/// The cgroup limits of a container, in the three controllers the guest's
/// kernel has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub memory_bytes: u64,
    pub pids: u64,
    /// CPU time per period, in microseconds: with `cpu_period`, a share of
    /// one CPU.
    pub cpu_quota: u64,
    pub cpu_period: u64,
}

impl Default for Limits {
    /// What `guest/bundle` sets: 64 MiB of memory, 64 processes and half
    /// a CPU.
    fn default() -> Self {
        Self {
            memory_bytes: 64 << 20,
            pids: 64,
            cpu_quota: 50_000,
            cpu_period: 100_000,
        }
    }
}

/// The `PATH` an image without one gets, as Docker gives it.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The capabilities of a container's processes: Docker's default set, which
/// is what images are written to run with. (`crun spec` grants three; a
/// package manager or a server that drops privileges needs more.)
const CAPABILITIES: [&str; 14] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_NET_RAW",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];

/// Who a container's process runs as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    /// Supplementary groups.
    pub additional_gids: Vec<u32>,
    /// The user's home directory, from the image's `/etc/passwd`.
    pub home: Option<String>,
}

/// A line of `/etc/passwd`: name, uid, gid, home.
fn passwd_entries(tree: &Tree) -> Vec<(String, u32, u32, String)> {
    let text = String::from_utf8_lossy(tree.read_file("/etc/passwd").unwrap_or_default());
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(':').collect();
            Some((
                f.first()?.to_string(),
                f.get(2)?.parse().ok()?,
                f.get(3)?.parse().ok()?,
                f.get(5)?.to_string(),
            ))
        })
        .collect()
}

/// A line of `/etc/group`: name, gid, members.
fn group_entries(tree: &Tree) -> Vec<(String, u32, Vec<String>)> {
    let text = String::from_utf8_lossy(tree.read_file("/etc/group").unwrap_or_default());
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(':').collect();
            let members = f.get(3).map(|m| {
                m.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            });
            Some((
                f.first()?.to_string(),
                f.get(2)?.parse().ok()?,
                members.unwrap_or_default(),
            ))
        })
        .collect()
}

/// Resolves an image's `User` (`""`, `name`, `uid`, `name:group`,
/// `uid:gid`, ...) the way Docker does: names are looked up in the image's
/// own `/etc/passwd` and `/etc/group`; a numeric user not in the passwd file
/// is gid 0; a user given with no group gets the groups that list it.
pub fn resolve_user(spec: &str, tree: &Tree) -> Result<User> {
    let (user, group) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let user = if user.is_empty() { "root" } else { user };
    let passwd = passwd_entries(tree);
    let groups = group_entries(tree);
    let entry = match user.parse::<u32>() {
        Ok(uid) => passwd.iter().find(|e| e.1 == uid).cloned().or(Some((
            String::new(),
            uid,
            0,
            String::new(),
        ))),
        Err(_) => passwd.iter().find(|e| e.0 == user).cloned(),
    };
    // An image with no passwd file at all can still run as root.
    let entry = match entry {
        Some(entry) => entry,
        None if user == "root" => ("root".to_owned(), 0, 0, "/root".to_owned()),
        None => {
            return Err(Error::Config(format!(
                "the user {user:?} is not in the image's /etc/passwd"
            )));
        }
    };
    let (name, uid, primary, home) = entry;
    let gid = match group {
        None => primary,
        Some(g) => match g.parse::<u32>() {
            Ok(gid) => gid,
            Err(_) => groups
                .iter()
                .find(|e| e.0 == g)
                .map(|e| e.1)
                .ok_or_else(|| {
                    Error::Config(format!("the group {g:?} is not in the image's /etc/group"))
                })?,
        },
    };
    let additional_gids = if group.is_none() && !name.is_empty() {
        groups
            .iter()
            .filter(|e| e.1 != gid && e.2.contains(&name))
            .map(|e| e.1)
            .collect()
    } else {
        Vec::new()
    };
    Ok(User {
        uid,
        gid,
        additional_gids,
        home: (!home.is_empty()).then_some(home),
    })
}

/// The process's environment: Docker's defaults, then the image's own
/// variables, which replace them.
fn environment(image: &[String], hostname: &str, home: &str) -> Vec<String> {
    let mut env: Vec<(String, String)> = vec![
        ("PATH".into(), DEFAULT_PATH.into()),
        ("HOSTNAME".into(), hostname.into()),
        ("TERM".into(), "xterm".into()),
        ("HOME".into(), home.into()),
    ];
    for var in image {
        let (key, value) = var.split_once('=').unwrap_or((var, ""));
        match env.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => value.clone_into(&mut slot.1),
            None => env.push((key.to_owned(), value.to_owned())),
        }
    }
    env.into_iter().map(|(k, v)| format!("{k}={v}")).collect()
}

/// The working directory the image asks for, as an absolute path.
#[must_use]
pub fn working_dir(image: &ImageConfig) -> String {
    match image.config.working_dir.as_deref() {
        None | Some("") => "/".to_owned(),
        Some(dir) if dir.starts_with('/') => dir.to_owned(),
        Some(dir) => format!("/{dir}"),
    }
}

/// The annotations in `config.json` that keep the image's Entrypoint and Cmd
/// apart (each a JSON array of strings, in a string, as annotations are
/// strings), because `process.args` has them joined. The guest's
/// `rvpod-image-bundle` uses them so that arguments replace the Cmd, as
/// `docker run IMAGE ARG...` does, and not the Entrypoint with it.
pub const ANNOTATION_ENTRYPOINT: &str = "uk.co.agilearn.rvpod.entrypoint";
/// See [`ANNOTATION_ENTRYPOINT`].
pub const ANNOTATION_CMD: &str = "uk.co.agilearn.rvpod.cmd";

/// crun's `config.json` for `image`, with the root filesystem `tree`
/// (which users and groups are resolved in), the container's `hostname` and
/// its cgroup `limits`.
///
/// The root is `rootfs` beside the config, writable (the guest puts an
/// overlay on it), and the process has a terminal, as the agent runs
/// containers as interactive sessions.
pub fn config_json(
    image: &ImageConfig,
    tree: &Tree,
    hostname: &str,
    limits: &Limits,
) -> Result<Value> {
    let run = &image.config;
    let mut args = run.entrypoint.clone().unwrap_or_default();
    args.extend(run.cmd.clone().unwrap_or_default());
    if args.is_empty() {
        return Err(Error::Config(
            "the image has neither an Entrypoint nor a Cmd to run".to_owned(),
        ));
    }
    let user = resolve_user(run.user.as_deref().unwrap_or(""), tree)?;
    let home = user.home.clone().unwrap_or_else(|| {
        if user.uid == 0 {
            "/root".to_owned()
        } else {
            "/".to_owned()
        }
    });
    let env = environment(run.env.as_deref().unwrap_or_default(), hostname, &home);
    let capabilities = json!(CAPABILITIES);
    let mut process_user = json!({"uid": user.uid, "gid": user.gid});
    if !user.additional_gids.is_empty() {
        process_user["additionalGids"] = json!(user.additional_gids);
    }
    let list = |l: &Option<Vec<String>>| json!(l.clone().unwrap_or_default()).to_string();
    Ok(json!({
        "ociVersion": "1.0.0",
        "annotations": {
            ANNOTATION_ENTRYPOINT: list(&run.entrypoint),
            ANNOTATION_CMD: list(&run.cmd),
        },
        "process": {
            "terminal": true,
            "user": process_user,
            "args": args,
            "env": env,
            "cwd": working_dir(image),
            "capabilities": {
                "bounding": capabilities,
                "effective": capabilities,
                "permitted": capabilities,
            },
            "rlimits": [{"type": "RLIMIT_NOFILE", "hard": 1024, "soft": 1024}],
            "noNewPrivileges": true,
        },
        "root": {"path": "rootfs", "readonly": false},
        "hostname": hostname,
        "mounts": [
            {"destination": "/proc", "type": "proc", "source": "proc"},
            {"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]},
            {"destination": "/dev/pts", "type": "devpts", "source": "devpts",
             "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]},
            {"destination": "/dev/shm", "type": "tmpfs", "source": "shm",
             "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]},
            {"destination": "/dev/mqueue", "type": "mqueue", "source": "mqueue",
             "options": ["nosuid", "noexec", "nodev"]},
            {"destination": "/sys", "type": "sysfs", "source": "sysfs",
             "options": ["nosuid", "noexec", "nodev", "ro"]},
            {"destination": "/sys/fs/cgroup", "type": "cgroup", "source": "cgroup",
             "options": ["nosuid", "noexec", "nodev", "relatime", "ro"]},
        ],
        "linux": {
            "resources": {
                "devices": [{"allow": false, "access": "rwm"}],
                "memory": {"limit": limits.memory_bytes},
                "pids": {"limit": limits.pids},
                "cpu": {"quota": limits.cpu_quota, "period": limits.cpu_period},
            },
            "namespaces": [
                {"type": "pid"}, {"type": "network"}, {"type": "ipc"},
                {"type": "uts"}, {"type": "mount"}, {"type": "cgroup"},
            ],
            "maskedPaths": [
                "/proc/acpi", "/proc/asound", "/proc/kcore", "/proc/keys",
                "/proc/latency_stats", "/proc/timer_list", "/proc/timer_stats",
                "/proc/sched_debug", "/proc/scsi", "/sys/firmware",
                "/sys/devices/virtual/powercap",
            ],
            "readonlyPaths": [
                "/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger",
            ],
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree_with(passwd: &str, group: &str) -> Tree {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in [("etc/passwd", passwd), ("etc/group", group)] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(0);
            builder.append_data(&mut h, path, data.as_bytes()).unwrap();
        }
        let mut tree = Tree::default();
        tree.apply_tar(&builder.into_inner().unwrap()[..]).unwrap();
        tree
    }

    fn alpine() -> Tree {
        tree_with(
            "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/:/sbin/nologin\n\
             app:x:1000:1000::/home/app:/bin/sh\n",
            "root:x:0:root\nwheel:x:10:root,app\naudio:x:18:app\napp:x:1000:\nnobody:x:65534:\n",
        )
    }

    fn image(json: &str) -> ImageConfig {
        ImageConfig::parse(json.as_bytes()).unwrap()
    }

    fn string_list(v: &Value) -> Vec<&str> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect()
    }

    #[test]
    fn entrypoint_and_cmd_make_the_arguments() {
        let tree = alpine();
        let cfg = |body: &str| config_json(&image(body), &tree, "python", &Limits::default());
        let both =
            cfg(r#"{"config": {"Entrypoint": ["/entry.sh", "--flag"], "Cmd": ["python3"]}}"#)
                .unwrap();
        assert_eq!(
            string_list(&both["process"]["args"]),
            ["/entry.sh", "--flag", "python3"]
        );
        let notes = |v: &Value, key: &str| -> Vec<String> {
            serde_json::from_str(v["annotations"][key].as_str().unwrap()).unwrap()
        };
        assert_eq!(notes(&both, ANNOTATION_ENTRYPOINT), ["/entry.sh", "--flag"]);
        assert_eq!(notes(&both, ANNOTATION_CMD), ["python3"]);
        let cmd = cfg(r#"{"config": {"Cmd": ["python3"], "Entrypoint": null}}"#).unwrap();
        assert_eq!(string_list(&cmd["process"]["args"]), ["python3"]);
        assert!(notes(&cmd, ANNOTATION_ENTRYPOINT).is_empty());
        assert_eq!(notes(&cmd, ANNOTATION_CMD), ["python3"]);
        let none = cfg(r#"{"config": {}}"#).unwrap_err();
        assert!(
            none.to_string().contains("neither an Entrypoint nor a Cmd"),
            "{none}"
        );
    }

    #[test]
    fn environment_working_directory_hostname_and_terminal() {
        let tree = alpine();
        let cfg = image(
            r#"{"config": {"Cmd": ["sh"], "WorkingDir": "srv/app",
                "Env": ["PATH=/opt/bin:/bin", "LANG=C.UTF-8", "EMPTY"]}}"#,
        );
        let c = config_json(&cfg, &tree, "my-app", &Limits::default()).unwrap();
        let env = string_list(&c["process"]["env"]);
        assert!(env.contains(&"PATH=/opt/bin:/bin"), "{env:?}");
        assert!(
            env.contains(&"LANG=C.UTF-8") && env.contains(&"EMPTY="),
            "{env:?}"
        );
        assert!(
            env.contains(&"HOSTNAME=my-app") && env.contains(&"TERM=xterm"),
            "{env:?}"
        );
        assert!(env.contains(&"HOME=/root"), "{env:?}");
        assert_eq!(env.iter().filter(|e| e.starts_with("PATH=")).count(), 1);
        assert_eq!(c["process"]["cwd"], "/srv/app");
        assert_eq!(c["hostname"], "my-app");
        assert_eq!(c["process"]["terminal"], true);
        assert_eq!(c["root"], json!({"path": "rootfs", "readonly": false}));
        let ns: Vec<&str> = c["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert_eq!(ns, ["pid", "network", "ipc", "uts", "mount", "cgroup"]);
        let dests: Vec<&str> = c["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["destination"].as_str().unwrap())
            .collect();
        assert_eq!(
            dests,
            [
                "/proc",
                "/dev",
                "/dev/pts",
                "/dev/shm",
                "/dev/mqueue",
                "/sys",
                "/sys/fs/cgroup"
            ]
        );
        // The default working directory is the root.
        let c = config_json(
            &image(r#"{"config": {"Cmd": ["sh"]}}"#),
            &tree,
            "x",
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(c["process"]["cwd"], "/");
    }

    #[test]
    fn users_are_resolved_in_the_images_own_files() {
        let tree = alpine();
        let user = |spec| resolve_user(spec, &tree).unwrap();
        assert_eq!(
            user(""),
            User {
                uid: 0,
                gid: 0,
                additional_gids: vec![10],
                home: Some("/root".into())
            }
        );
        // By name: the passwd gid, the home directory and the groups that list the user.
        assert_eq!(
            user("app"),
            User {
                uid: 1000,
                gid: 1000,
                additional_gids: vec![10, 18],
                home: Some("/home/app".into())
            }
        );
        // By number: found in passwd, or gid 0 if not there.
        assert_eq!(user("1000").gid, 1000);
        assert_eq!(
            user("4242"),
            User {
                uid: 4242,
                gid: 0,
                additional_gids: vec![],
                home: None
            }
        );
        // With a group: that group, and no supplementary ones.
        assert_eq!(
            user("app:audio"),
            User {
                uid: 1000,
                gid: 18,
                additional_gids: vec![],
                home: Some("/home/app".into())
            }
        );
        assert_eq!(user("1000:5").gid, 5);
        assert_eq!(user("nobody:nobody").uid, 65534);
        assert!(resolve_user("ghost", &tree).is_err());
        assert!(resolve_user("app:ghosts", &tree).is_err());
        // No passwd at all: root works, a name does not.
        let empty = Tree::default();
        assert_eq!(resolve_user("", &empty).unwrap().uid, 0);
        assert!(resolve_user("app", &empty).is_err());

        let c = config_json(
            &image(r#"{"config": {"Cmd": ["sh"], "User": "app"}}"#),
            &tree,
            "x",
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(
            c["process"]["user"],
            json!({"uid": 1000, "gid": 1000, "additionalGids": [10, 18]})
        );
        assert!(string_list(&c["process"]["env"]).contains(&"HOME=/home/app"));
    }

    /// `guest/bundle` makes a bundle with no image, by hand: its limits must be
    /// the policy's defaults.
    #[test]
    fn the_default_limits_are_the_guest_bundles() {
        let script =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/bundle"))
                .unwrap();
        let l = Limits::default();
        for line in [
            format!(
                "resources[\"memory\"] = {{\"limit\": {} * 1024 * 1024}}",
                l.memory_bytes >> 20
            ),
            format!("resources[\"pids\"] = {{\"limit\": {}}}", l.pids),
            format!(
                "resources[\"cpu\"] = {{\"quota\": {}, \"period\": {}}}",
                l.cpu_quota, l.cpu_period
            ),
        ] {
            assert!(
                script.contains(&line),
                "guest/bundle no longer has `{line}`"
            );
        }
        let c = config_json(
            &image(r#"{"config": {"Cmd": ["sh"]}}"#),
            &Tree::default(),
            "x",
            &l,
        )
        .unwrap();
        assert_eq!(c["linux"]["resources"]["memory"]["limit"], 64 << 20);
    }
}
