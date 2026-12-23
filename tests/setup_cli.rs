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
fn setup_help_stampa_uso() {
    let out = bin().args(["setup", "--help"]).output().unwrap();
    assert!(out.status.success());
    assert!(output_text(&out).contains("audiolink setup"), "{}", output_text(&out));
}

#[test]
fn status_senza_config_messaggio_chiaro() {
    let path = std::env::temp_dir().join(format!(
        "audiolink_missing_cfg_{}",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    let out = bin()
        .args(["status", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = output_text(&out);
    assert!(text.contains("configuration"), "{text}");
    assert!(text.contains(&path.display().to_string()), "{text}");
}

#[test]
fn recv_con_config_invalida_rifiuta() {
    let path = std::env::temp_dir().join(format!(
        "audiolink_bad_cfg_{}",
        std::process::id()
    ));
    fs::write(&path, "role=sconosciuto\n").unwrap();
    let out = bin().args(["recv", "--config"]).arg(&path).output().unwrap();
    assert!(!out.status.success());
    let text = output_text(&out);
    assert!(text.contains("line 1"), "{text}");
    let _ = fs::remove_file(&path);
}
