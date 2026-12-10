//! Every command maps a refused request to exit 2 with the same message. A panic takes the same path
//! (`commands::guarded`), covered by its unit test.

use std::process::{Command, Output};

fn packprune(dir: &tempfile::TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_packprune"))
        .current_dir(dir.path())
        .env_remove("PACKPRUNE_LOG")
        .env_remove("PACKPRUNE_CONFIG")
        .args(args)
        .output()
        .expect("packprune runs")
}

#[test]
fn every_command_exits_2_on_a_missing_client_jar() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("pack")).unwrap();
    for args in [
        &["optimise", "pack", "-o", "out.zip"][..],
        &["check", "pack"],
        &["report", "pack", "--out", "reports"],
        &["diff", "pack", "pack"],
        &["self-test"],
    ] {
        let output = packprune(&dir, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert_eq!(
            stderr, "refused: a client jar is required: --client-jar or [vanilla] client_jar\n",
            "{args:?}"
        );
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn squash_exits_2_on_unreadable_settings() {
    let dir = tempfile::tempdir().unwrap();
    let output = packprune(&dir, &["squash", "absent.toml"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stdout).starts_with("! "),
        "{output:?}"
    );
}
