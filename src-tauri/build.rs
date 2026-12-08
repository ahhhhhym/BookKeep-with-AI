fn main() {
    let manifest = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let repository = manifest.parent().unwrap();
    let safe = format!(
        "safe.directory={}",
        repository.to_string_lossy().replace('\\', "/")
    );
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", &safe])
            .current_dir(repository)
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={}", repository.join(head).display());
    }
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(path) = git(&["rev-parse", "--git-path", &reference]) {
            println!("cargo:rerun-if-changed={}", repository.join(path).display());
        }
    }
    let commit = git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=BOOKKEEP_DATASET_APP_COMMIT={commit}");
    tauri_build::build();
}
