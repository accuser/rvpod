//! `rvpod image`: the pre-built image pipeline's command line (see
//! `rvpod-oci`).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use rvpod_oci::registry::Registry;
use rvpod_oci::{BlobCache, Caps, Platform, Reference, disk, image, precompile as python};

use crate::precompile::{self, Guest};

/// What `rvpod image` was asked to do.
struct Args {
    reference: String,
    out: Option<String>,
    size_mib: Option<u64>,
    platform: Platform,
    cache: Option<String>,
    caps: Caps,
    /// `build --precompile`: compile Python's library in the guest first.
    precompile: bool,
    /// The guest to do it in (see [`Guest`]).
    kernel: Option<String>,
    root_disk: Option<String>,
    /// `digest --primary-only`: fail rather than take the mirror's word.
    primary_only: bool,
}

/// A positive number of MiB, as bytes.
fn mib(text: &str, flag: &str) -> Result<u64, String> {
    text.parse::<u64>()
        .ok()
        .filter(|mib| *mib > 0)
        .and_then(|mib| mib.checked_mul(1 << 20))
        .ok_or_else(|| format!("{flag} needs a number of MiB"))
}

fn parse(mut args: impl Iterator<Item = String>, build: bool) -> Result<Args, String> {
    let mut parsed = Args {
        reference: String::new(),
        out: None,
        size_mib: None,
        platform: Platform::linux_riscv64(),
        cache: None,
        caps: Caps::default(),
        precompile: false,
        kernel: None,
        root_disk: None,
        primary_only: false,
    };
    let value = |args: &mut dyn Iterator<Item = String>, flag: &str| {
        args.next().ok_or_else(|| format!("{flag} needs a value"))
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" if build => parsed.out = Some(value(&mut args, "--out")?),
            "--size" if build => {
                parsed.size_mib = Some(
                    value(&mut args, "--size")?
                        .parse()
                        .ok()
                        .filter(|mib| *mib > 0)
                        .ok_or("--size needs a number of MiB")?,
                );
            }
            "--max-layer-mib" if build => {
                parsed.caps.layer = mib(&value(&mut args, "--max-layer-mib")?, "--max-layer-mib")?;
            }
            "--max-image-mib" if build => {
                parsed.caps.image = mib(&value(&mut args, "--max-image-mib")?, "--max-image-mib")?;
            }
            "--precompile" if build => parsed.precompile = true,
            "--kernel" if build => parsed.kernel = Some(value(&mut args, "--kernel")?),
            "--root-disk" if build => parsed.root_disk = Some(value(&mut args, "--root-disk")?),
            "--primary-only" if !build => parsed.primary_only = true,
            "--platform" => {
                parsed.platform =
                    Platform::parse(&value(&mut args, "--platform")?).map_err(|e| e.to_string())?;
            }
            "--cache" => parsed.cache = Some(value(&mut args, "--cache")?),
            flag if flag.starts_with("--") => return Err(format!("unknown option `{flag}`")),
            _ if parsed.reference.is_empty() => parsed.reference = arg,
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    if parsed.reference.is_empty() {
        return Err("missing image reference".into());
    }
    if build && parsed.out.is_none() {
        return Err("image build needs --out FILE".into());
    }
    if (parsed.kernel.is_some() || parsed.root_disk.is_some()) && !parsed.precompile {
        return Err("--kernel and --root-disk are for --precompile".into());
    }
    Ok(parsed)
}

/// The blob cache: `--cache`, else `RVPOD_OCI_CACHE`, else a directory in
/// the user's cache (`$XDG_CACHE_HOME` or `~/.cache`).
fn cache_dir(arg: Option<&str>) -> Result<PathBuf, String> {
    if let Some(dir) = arg {
        return Ok(dir.into());
    }
    if let Some(dir) = std::env::var_os("RVPOD_OCI_CACHE") {
        return Ok(dir.into());
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .ok_or("no cache directory: pass --cache DIR or set RVPOD_OCI_CACHE")?;
    Ok(base.join("rvpod/oci"))
}

/// `rvpod image build <ref> --out FILE [--size MIB] [--platform P] [--cache DIR]
/// [--max-layer-mib N] [--max-image-mib N] [--precompile [--kernel FILE] [--root-disk FILE]]`,
/// `rvpod image resolve <ref> [--platform P] [--cache DIR]` and
/// `rvpod image digest <ref> [--primary-only]`.
pub fn run(mut args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    match args.next().as_deref() {
        Some("build") => build(args),
        Some("resolve") => resolve(args),
        Some("digest") => digest(args),
        Some(other) => Err(format!("unknown image command `{other}`")),
        None => Err("image needs a command: build or resolve".into()),
    }
}

/// `rvpod image digest <ref> [--primary-only]`: the digest of what the
/// reference names now (the index's, for a multi-platform image), from a HEAD
/// request, which Docker Hub does not count against its pull limits. For
/// naming a cache.
///
/// If the registry refused with `429` and the mirror answered, the digest may
/// be of a tag the registry has since moved (a mirror keeps what it was
/// asked for). That is said on stderr, loudly; with `--primary-only` (which CI
/// passes, so that a cache is never keyed on a stale digest) it is an error.
fn digest(args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    let args = parse(args, false)?;
    let image = Reference::parse(&args.reference).map_err(|e| e.to_string())?;
    let registry = Registry::new(&image);
    let digest = registry.top_digest(&image).map_err(|e| e.to_string())?;
    if registry.using_mirror() {
        if args.primary_only {
            return Err(format!(
                "{} resolved through the mirror, which may hold a tag the registry has since moved; \
                 not using {digest} (--primary-only). Try again later, or pin the image by digest",
                args.reference
            ));
        }
        eprintln!(
            "rvpod: WARNING: {} was resolved through the mirror, not the registry: {digest} may be \
             stale, and a cache named by it may be of an older image",
            args.reference
        );
    }
    println!("{digest}");
    Ok(ExitCode::SUCCESS)
}

fn resolve(args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    let args = parse(args, false)?;
    let image = Reference::parse(&args.reference).map_err(|e| e.to_string())?;
    let cache = BlobCache::new(cache_dir(args.cache.as_deref())?);
    let registry = Registry::new(&image);
    let resolved =
        image::resolve(&registry, &cache, &image, &args.platform).map_err(|e| e.to_string())?;
    let index = if resolved.top == resolved.manifest {
        String::new()
    } else {
        format!(" (from index {})", resolved.top)
    };
    eprintln!(
        "rvpod: {image} is {} for {}{index}",
        resolved.manifest, args.platform
    );
    // The digest that pins the image, alone on stdout for scripts.
    println!("{}", resolved.manifest);
    Ok(ExitCode::SUCCESS)
}

fn build(args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    let args = parse(args, true)?;
    // Files owned by root are made as root or under fakeroot: an ordinary user
    // runs the whole build again under fakeroot, before any download.
    if disk::needs_fakeroot() {
        let again: Vec<OsString> = std::env::args_os().skip(1).collect();
        let code = disk::rerun_under_fakeroot(&again).map_err(|e| e.to_string())?;
        return Ok(ExitCode::from(code));
    }
    let image = Reference::parse(&args.reference).map_err(|e| e.to_string())?;
    let out = PathBuf::from(args.out.as_deref().ok_or("image build needs --out FILE")?);
    let cache = BlobCache::new(cache_dir(args.cache.as_deref())?);
    let registry = Registry::new(&image);
    let options = image::Options {
        platform: args.platform,
        size_mib: args.size_mib,
        caps: args.caps,
        ..image::Options::default()
    };
    let mut log = |message: String| eprintln!("rvpod: {message}");
    let mut prepared =
        image::prepare(&registry, &cache, &image, &options, &mut log).map_err(|e| e.to_string())?;
    if args.precompile {
        let guest = Guest {
            kernel: args
                .kernel
                .clone()
                .unwrap_or_else(|| "target/linux/Image".to_owned()),
            root_disk: args
                .root_disk
                .clone()
                .unwrap_or_else(|| "target/linux/rootfs.ext4".to_owned()),
        };
        precompile_python(&mut prepared, &guest, &out, &options, &mut log)?;
    }
    image::write(&prepared, &out, &options, &mut log).map_err(|e| e.to_string())?;
    let built = prepared;
    // The pinned digest, alone on stdout for scripts.
    println!("{}", built.resolved.manifest);
    Ok(ExitCode::SUCCESS)
}

/// Runs the image's Python over its library in the guest, and adds the
/// bytecode it made to the image's tree (see `rvpod_oci::precompile`).
///
/// The guest needs a disk to run the image from, so the tree is written to a
/// scratch disk first, beside `out` (and removed): the same code that writes
/// the real disk, so what the guest compiles is what the disk will hold.
fn precompile_python(
    prepared: &mut image::Prepared,
    guest: &Guest,
    out: &std::path::Path,
    options: &image::Options,
    log: &mut dyn FnMut(String),
) -> Result<(), String> {
    let dirs = python::python_dirs(&prepared.tree);
    if dirs.is_empty() {
        return Err(
            "--precompile is for an image with Python (/usr/local/lib/python3.N or /usr/lib/python3.N), and this has none (for an image without Python, leave out --precompile; scripts/build-image.sh takes PRECOMPILE=0)"
                .to_owned(),
        );
    }
    log(format!("compiling {} in the guest", dirs.join(", ")));
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let scratch = tempfile::Builder::new()
        .prefix(".rvpod-precompile-")
        .tempfile_in(parent)
        .map_err(|e| format!("{}: {e}", parent.display()))?;
    image::write(prepared, scratch.path(), options, &mut |_| {}).map_err(|e| e.to_string())?;
    let (archive, cost) = precompile::compile(guest, scratch.path(), &python::command(&dirs), log)?;
    drop(scratch);
    let folded = python::fold(&mut prepared.tree, archive).map_err(|e| e.to_string())?;
    if folded.files == 0 {
        return Err("the guest compiled nothing".to_owned());
    }
    log(format!(
        "precompiled {} modules ({} MiB of bytecode{}): {} instructions from the container's start, {} in all, {:.1} s",
        folded.files,
        folded.bytes >> 20,
        if folded.ignored > 0 {
            format!(", {} other files ignored", folded.ignored)
        } else {
            String::new()
        },
        cost.compile_instret,
        cost.instret,
        cost.wall.as_secs_f64()
    ));
    Ok(())
}
