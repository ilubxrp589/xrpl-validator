fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The package directory as cargo passes it to THIS run, not `env!` (the path the build script was compiled in):
    // cargo hashes path packages relative to the workspace, so checkouts sharing one target dir reuse one compiled
    // build script, and an `env!` path would read another checkout's proto and write its stale protocol.rs here.
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("proto");

    prost_build::Config::new()
        .out_dir(manifest_dir.join("src/peer"))
        .compile_protos(&[proto_dir.join("xrpl.proto")], &[&proto_dir])?;

    println!("cargo:rerun-if-changed=../../proto/xrpl.proto");

    // The commit in version::PEER_VERSION: BUILD_COMMIT as `git archive` wrote it (the deploy build), else the
    // checkout's HEAD (gate and dev builds), else "dev".
    println!("cargo:rerun-if-changed=BUILD_COMMIT");
    let stamped = std::fs::read_to_string("BUILD_COMMIT").unwrap_or_default();
    let stamped = stamped.trim();
    let commit = if !stamped.is_empty() && !stamped.contains('$') {
        stamped.to_string()
    } else {
        std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "dev".to_string())
    };
    println!("cargo:rustc-env=XRPL_BUILD_COMMIT={commit}");
    Ok(())
}
