use std::io::Read;

use dsh_attachment::AttachmentStore;

#[test]
fn aliases_preserve_the_same_bytes_under_portable_names() {
    let temp = tempfile::tempdir().expect("scratch");
    let source = AttachmentStore::new(temp.path().join("source"));
    let content = b"\0\xca\xfe\r\n";
    let first = source
        .save_file(&content[..], r"C:\private\CON.bin")
        .expect("file");
    let second = source
        .save_file(&content[..], "/private/renamed.bin")
        .expect("alias");
    assert_eq!(first.name, "_CON.bin");
    assert_eq!(second.name, "renamed.bin");
    assert_eq!(first.attachment_id, second.attachment_id);
    let path = source.file_path(&first).expect("stored path");
    let other_path = source.file_path(&second).expect("stored alias");
    assert_eq!(std::fs::read(path).expect("file bytes"), content);
    assert_eq!(std::fs::read(other_path).expect("alias bytes"), content);
    assert!(source.root().join("file-objects").exists());
    let catalog = AttachmentStore::under_catalog(&temp.path().join("published"));
    catalog
        .copy_file_from(&source, &first)
        .expect("offline copy");
    let mut buffer = Vec::new();
    catalog
        .open_file(&first)
        .expect("verified handle")
        .read_to_end(&mut buffer)
        .expect("file");
    assert_eq!(buffer, content);
}

#[test]
fn file_references_reject_traversal_and_size_mismatches_and_allow_empty_files() {
    let temp = tempfile::tempdir().expect("scratch");
    let store = AttachmentStore::new(temp.path().to_owned());
    let reference = store.save_file(&[][..], "..").expect("empty attachment");
    assert_eq!(reference.name, "file");
    assert_eq!(reference.bytes, 0);
    assert!(
        store
            .open_file(&reference)
            .expect("empty file")
            .metadata()
            .expect("stat")
            .is_file()
    );
    let mut forged = reference.clone();
    forged.name = "../file".into();
    assert!(store.file_path(&forged).is_err());
    forged = reference;
    forged.bytes += 1;
    assert!(store.open_file(&forged).is_err());
}
