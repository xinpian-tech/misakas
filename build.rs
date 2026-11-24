fn main() {
    println!("cargo:rerun-if-changed=web/markdown.ts");
    println!("cargo:rerun-if-changed=web/connection.ts");
    println!("cargo:rerun-if-changed=web/app.ts");
    println!("cargo:rerun-if-changed=web/motion.ts");
    println!("cargo:rerun-if-changed=web/tsconfig.json");
    let status = std::process::Command::new("tsc")
        .args(["-p", "web", "--outDir"])
        .arg(std::env::var_os("OUT_DIR").unwrap())
        .status()
        .expect("TypeScript compiler missing. Run cargo inside nix develop.");
    assert!(status.success(), "TypeScript compilation failed");
}
