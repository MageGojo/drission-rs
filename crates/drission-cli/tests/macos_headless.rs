//! An unwritable background bundle must not silently launch the original app.
#![cfg(all(target_os = "macos", feature = "cdp"))]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn cannot_prepare_background_app_does_not_run_original() {
    let root = std::env::temp_dir().join(format!("drs-dock-{}", rand::random::<u64>()));
    let contents = root.join("Fixture.app/Contents");
    let exe = contents.join("MacOS/Fixture");
    let marker = root.join("launched");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(
        contents.join("Info.plist"),
        "<plist version=\"1.0\"><dict/></plist>",
    )
    .unwrap();
    std::fs::write(&exe, "#!/bin/sh\n: > \"$MARKER\"\nexit 1\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Use a regular file as the cache root so preparation fails even as root.
    let result = Command::new(env!("CARGO_BIN_EXE_drs"))
        .args(["serve", "--headless"])
        .env("DRS_CLI_DIR", root.join("cli"))
        .env("CHROME_BIN", &exe)
        .env("DRISSION_CACHE", &exe)
        .env("MARKER", &marker)
        .env_remove("DRISSION_MACOS_DOCK")
        .output()
        .unwrap();
    let launched = marker.exists();
    std::fs::remove_dir_all(root).unwrap();
    assert!(!result.status.success());
    assert!(
        !launched,
        "background preparation failure ran the original executable"
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("未启动原应用"));
}
