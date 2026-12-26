//! `--help` of the real program, with invented keys in the environment.

use std::process::Command;

#[test]
fn help_names_the_variable_and_not_the_key() {
    for args in [&["--help"][..], &["search", "--help"], &["init", "--help"], &["migrate", "--help"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_enscrive"))
            .args(args)
            .env("ENSCRIVE_API_KEY", "invented-key-7c1e")
            .env("ENSCRIVE_EMBEDDING_PROVIDER_KEY", "invented-provider-key-7c1e")
            .output()
            .expect("run enscrive");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        // The key flags are listed in the main help only.
        assert!(args.len() > 1 || text.contains("ENSCRIVE_API_KEY"), "{args:?}: {text}");
        assert!(text.contains("Usage"), "{args:?}: {text}");
        assert!(!text.contains("7c1e"), "{args:?} shows a key");
    }
}
