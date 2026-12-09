use codegraph::binary::{BinaryArchitecture, BinaryDocument};
use codegraph::Error;
use std::path::Path;

#[test]
fn pe_extensions_are_recognized_case_insensitively() {
    assert!(BinaryDocument::is_supported_path(Path::new("game.exe")));
    assert!(BinaryDocument::is_supported_path(Path::new("PLUGIN.DLL")));
    assert!(!BinaryDocument::is_supported_path(Path::new("game.elf")));
}

#[test]
fn unsupported_magic_is_rejected_without_guessing() {
    let error = match BinaryDocument::parse(b"not an executable".to_vec()) {
        Ok(_) => panic!("non-PE data should not parse as a binary"),
        Err(error) => error,
    };
    assert!(matches!(error, Error::BinaryParse(_)));
}

#[test]
fn architecture_metadata_has_stable_labels() {
    assert_eq!(BinaryArchitecture::X86.bitness(), Some(32));
    assert_eq!(BinaryArchitecture::X86_64.bitness(), Some(64));
    assert_eq!(BinaryArchitecture::X86.label(), "x86");
    assert_eq!(BinaryArchitecture::X86_64.label(), "x86-64");
}
