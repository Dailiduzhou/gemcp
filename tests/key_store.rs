#[path = "../src/error.rs"]
pub mod error;
#[path = "../src/key.rs"]
pub mod key;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use error::KeyError;
use key::KeyStore;
use std::{fs, process::Command};

#[test]
fn ensure_generates_and_persists_256_bits() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("auth");
    let store = KeyStore::ensure(&dir).unwrap();
    let key = fs::read_to_string(dir.join("test-key")).unwrap();
    assert_eq!(key.len(), 43);
    assert!(
        key.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    assert_eq!(URL_SAFE_NO_PAD.decode(&key).unwrap().len(), 32);
    assert!(store.verify(key.as_bytes()));
    assert!(!store.verify(&key.as_bytes()[..42]));
    let reopened = KeyStore::ensure(&dir).unwrap();
    assert!(reopened.verify(key.as_bytes()));
    assert!(KeyStore::show(&dir).unwrap() == key);
    assert!(!dir.join("test-key.tmp").exists());
}

#[cfg(unix)]
#[test]
fn private_permissions_are_set_and_repaired_on_load() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("auth");
    let file = dir.join("test-key");
    let key = KeyStore::rotate(&dir).unwrap();
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mode = || fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(), 0o600);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(KeyStore::ensure(&dir).unwrap().verify(key.as_bytes()));
    assert_eq!(mode(), 0o600);
}

#[test]
fn rotation_is_immediate_even_with_matching_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let file = dir.join("test-key");
    let first = KeyStore::rotate(dir).unwrap();
    let store = KeyStore::ensure(dir).unwrap();
    let time = fs::metadata(&file).unwrap().modified().unwrap();
    let second = KeyStore::rotate(dir).unwrap();
    #[cfg(unix)]
    fs::File::open(&file).unwrap().set_modified(time).unwrap();
    assert!(first != second);
    assert!(!store.verify(first.as_bytes()));
    assert!(store.verify(second.as_bytes()));
    assert!(!dir.join("test-key.tmp").exists());
}

#[test]
fn invalid_files_are_rejected_without_leaking_or_replacing_them() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test-key");
    for value in ["short".to_string(), "a".repeat(42) + "!", "b".repeat(44)] {
        fs::write(&file, &value).unwrap();
        let err = KeyStore::ensure(dir.path()).err().unwrap();
        assert!(matches!(err, KeyError::Invalid));
        assert!(!err.to_string().contains(&value));
        assert_eq!(fs::read_to_string(&file).unwrap(), value);
    }
}

#[test]
fn reload_retries_after_transient_failure_and_trims_whitespace() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let file = dir.join("test-key");
    let key = KeyStore::rotate(dir).unwrap();
    fs::write(&file, format!("{key} \r\n")).unwrap();
    let store = KeyStore::ensure(dir).unwrap();
    assert!(store.verify(key.as_bytes()));
    fs::remove_file(file).unwrap();
    assert!(store.verify(key.as_bytes()));
    let new = KeyStore::rotate(dir).unwrap();
    assert!(!store.verify(key.as_bytes()));
    assert!(store.verify(new.as_bytes()));
}

#[test]
fn key_cli_has_clean_stdout_and_show_never_creates_a_key() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("auth");
    let run = |action: &str, domain: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gemcp"));
        cmd.env_clear()
            .env("GEMCP_KEY_DIR", &dir)
            .env("GEMCP_PORT", "9191")
            .env("GEMCP_LOG_LEVEL", "trace");
        if let Some(domain) = domain {
            cmd.env("GEMCP_DOMAIN", domain);
        }
        cmd.args(["key", action]).output().unwrap()
    };
    let missing = run("show", None);
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("gemcp serve"));
    assert!(!dir.exists());

    let rotated = run("rotate", None);
    let key = KeyStore::show(&dir).unwrap();
    assert!(rotated.status.success());
    assert!(rotated.stdout == format!("http://127.0.0.1:9191/mcp/{key}\n").as_bytes());
    let shown = run("show", Some("mcp.example.com"));
    assert!(shown.status.success());
    assert!(shown.stdout == format!("https://mcp.example.com/mcp/{key}\n").as_bytes());
    for output in [rotated, shown] {
        assert!(!String::from_utf8_lossy(&output.stderr).contains(&key));
    }
}

#[test]
fn default_serve_and_usage_exit_codes() {
    for args in [&[][..], &["serve"], &["invalid"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_gemcp"))
            .env_clear()
            .args(args)
            .output()
            .unwrap();
        if args == ["invalid"] {
            assert_eq!(output.status.code(), Some(2));
        } else {
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("GEMCP_DOMAIN"));
        }
    }
}
