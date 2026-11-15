//! `rvpod image`: the pre-built image pipeline's command line (see
//! `rvpod-oci`).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use rvpod_oci::registry::Registry;
use rvpod_oci::{BlobCache, Caps, Platform, Reference, disk, image};

/// What `rvpod image` was asked to do.
struct Args {
    reference: String,
    out: Option<String>,
    size_mib: Option<u64>,
    platform: Platform,
    cache: Option<String>,
    caps: Caps,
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
/// [--max-layer-mib N] [--max-image-mib N]`,
/// `rvpod image resolve <ref> [--platform P] [--cache DIR]` and
/// `rvpod image digest <ref>`.
pub fn run(mut args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    match args.next().as_deref() {
        Some("build") => build(args),
        Some("resolve") => resolve(args),
        Some("digest") => digest(args),
        Some(other) => Err(format!("unknown image command `{other}`")),
        None => Err("image needs a command: build or resolve".into()),
    }
}

/// `rvpod image digest <ref>`: the digest of what the reference names now
/// (the index's, for a multi-platform image), from a HEAD request, which
/// Docker Hub does not count against its pull limits. For naming a cache.
fn digest(args: impl Iterator<Item = String>) -> Result<ExitCode, String> {
    let args = parse(args, false)?;
    let image = Reference::parse(&args.reference).map_err(|e| e.to_string())?;
    let digest = Registry::new(&image)
        .top_digest(&image)
        .map_err(|e| e.to_string())?;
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
    let built = image::build(&registry, &cache, &image, &out, &options, &mut |message| {
        eprintln!("rvpod: {message}");
    })
    .map_err(|e| e.to_string())?;
    // The pinned digest, alone on stdout for scripts.
    println!("{}", built.resolved.manifest);
    Ok(ExitCode::SUCCESS)
}
