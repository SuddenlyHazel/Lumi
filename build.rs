//! Build the embedded interface and prepare the pinned guest bits at compile time.
use std::{env, error::Error, fs, io, path::Path, process::Command};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn run(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|err| io::Error::new(err.kind(), format!("Cannot start {program}: {err}")))?;
    if !status.success() {
        return Err(format!("{program} {args:?} failed with {status}").into());
    }
    Ok(())
}

fn main() -> Result<()> {
    // Different Cargo profiles can build at the same time. They share npm's
    // install tree, Vite output and the toolchain archive.
    fs::create_dir_all("target")?;
    let lockfile = fs::File::create("target/lumi-build.lock")?;
    lockfile.lock()?;
    for path in [
        "web/package-lock.json",
        "web/package.json",
        "web/index.html",
        "web/public",
        "web/src",
        "web/vite.config.ts",
        "web/runtime.config.ts",
        "web/svelte.config.js",
        "web/tsconfig.json",
        "scripts/prepare-vm",
        "scripts/prepare-tools",
        "guest/Containerfile",
        "guest/check.mjs",
        "guest/package.json",
        "guest/package-lock.json",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    if env::var_os("CARGO_FEATURE_MICROVM").is_some() {
        prepare_vm()?;
    }
    // Limit npm work on Rust-only edits and refresh dependencies if the lock changed.
    let stamp = Path::new("web/node_modules/.lumi-lock");
    let lock = fs::read("web/package-lock.json")?;
    if fs::read(stamp).ok().as_ref() != Some(&lock) {
        run("npm", &["--prefix", "web", "ci", "--no-audit", "--no-fund"])?;
        fs::write(stamp, lock)?;
    }
    run("npm", &["--prefix", "web", "run", "build"])
}

fn prepare_vm() -> Result<()> {
    if env::var("TARGET")? != "x86_64-unknown-linux-gnu" {
        return Err(
            "The bundled VM targets Linux x86-64. Use --no-default-features to skip it.".into(),
        );
    }
    run("./scripts/prepare-vm", &[])?;
    run("./scripts/prepare-tools", &[])?;
    // Link the compressed toolchain as read-only data. Avoid copying hundreds
    // of megabytes into every intermediate Rust metadata representation.
    let out = env::var("OUT_DIR")?;
    let blob = format!("{out}/tools.o");
    run(
        "ld",
        &[
            "-r",
            "-b",
            "binary",
            "-o",
            &blob,
            "target/lumi-tools.tar.zst",
        ],
    )?;
    run(
        "objcopy",
        &[
            "--rename-section",
            ".data=.rodata,alloc,load,readonly,data,contents",
            &blob,
        ],
    )?;
    println!("cargo:rustc-link-arg={blob}");
    println!(
        "cargo:rustc-env=LUMI_TOOLS_BYTES={}",
        fs::metadata("target/lumi-tools.tar.zst")?.len()
    );
    let digest = fs::read_to_string("target/lumi-tools.tar.zst.inputs")?;
    let id = digest.get(..16).ok_or("Invalid guest toolchain digest")?;
    println!("cargo:rustc-env=LUMI_TOOLS_ID={id}");
    Ok(())
}
