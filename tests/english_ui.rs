use std::fs;
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_audiolink"))
}

fn output_text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn help_is_english() {
    let out = bin().arg("--help").output().unwrap();
    assert!(out.status.success());
    let text = output_text(&out);
    for needle in ["AudioLink", "setup", "status", "send", "recv", "token generate"] {
        assert!(text.contains(needle), "missing {needle:?} in help");
    }
}

#[test]
fn parse_errors_are_english() {
    let a = bin().arg("nosuchcmd").output().unwrap();
    assert!(!a.status.success());
    assert!(output_text(&a).contains("unknown subcommand"), "{}", output_text(&a));

    let b = bin().args(["recv", "--listen", "1.2.3.4:0"]).output().unwrap();
    assert!(!b.status.success());
    assert!(output_text(&b).contains("port cannot be 0"), "{}", output_text(&b));

    let c = bin().args(["recv", "--bogus"]).output().unwrap();
    assert!(!c.status.success());
    assert!(output_text(&c).contains("invalid option for"), "{}", output_text(&c));
}

#[test]
fn readmes_are_bilingual_and_in_sync() {
    let root = env!("CARGO_MANIFEST_DIR");
    let en = fs::read_to_string(format!("{root}/README.md"))
        .expect("README.md (English) must exist");
    let it = fs::read_to_string(format!("{root}/README.it.md"))
        .expect("README.it.md (Italian) must exist");
    for doc in [&en, &it] {
        assert!(doc.contains("audiolink setup"), "missing setup command");
        assert!(doc.contains("audiolink status"), "missing status command");
        assert!(doc.contains("47830"), "missing port");
    }
    assert!(en.contains("Setup for another person"));
    assert!(it.contains("Configurazione per un'altra persona"));
}
