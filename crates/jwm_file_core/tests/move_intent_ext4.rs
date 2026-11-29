//! Opt-in fixture for the two dedicated ext4 images created by move-intent-ext4.sh.
use jwm_file_core::{
    Cancellation, ContentMatch, ContentVerifyError, DirectoryHandle, FileIdentity, MoveIntent,
    MoveIntentSlot, inventory_move_intents, prepare_move_intent, read_move_intent,
    review_move_intent_contents,
};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

fn identity(path: &Path) -> FileIdentity {
    let stat = fs::metadata(path).unwrap();
    FileIdentity {
        device: stat.dev(),
        inode: stat.ino(),
    }
}

#[test]
#[ignore = "requires two disposable block-backed ext4 mounts"]
fn move_intent_across_ext4_volume_lifecycle() {
    let phase = env::var("JWM_FILES_EXT4_PHASE").unwrap();
    let root = PathBuf::from(env::var_os("JWM_FILES_EXT4_FIXTURE").unwrap());
    assert_eq!(root.parent(), Some(Path::new("/tmp")));
    assert!(
        root.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("jwm-move-volumes."))
    );
    let source = root.join("source");
    let target = root.join("target");
    let source_file = source.join("source.bin");
    let target_file = target.join("target.bin");
    let seed_path = root.join("witness");
    let held = DirectoryHandle::open(&source).unwrap();
    let data = b"two volumes; original bytes";
    let private_record = source.join(".jwm-files-move-v1/00/intent");

    if phase == "prepare" {
        assert_ne!(identity(&source).device, identity(&target).device);
        assert_ne!(identity(&root).device, identity(&source).device);
        assert_ne!(identity(&root).device, identity(&target).device);
        assert!(matches!(
            inventory_move_intents(&held, &source).unwrap()[0],
            MoveIntentSlot::Free
        ));
        fs::write(&source_file, data).unwrap();
        fs::write(&target_file, data).unwrap();
        let record = MoveIntent {
            source_parent: held.identity(),
            source_file: identity(&source_file),
            source_name: "source.bin".into(),
            destination_parent: identity(&target),
            destination_file: identity(&target_file),
            destination_path: target,
            destination_name: "target.bin".into(),
        };
        assert_eq!(prepare_move_intent(&held, &source, &record).unwrap(), 0);
        fs::write(seed_path, record.encode().unwrap()).unwrap();
        return;
    }

    let bytes = fs::read(seed_path).unwrap();
    let record = MoveIntent::decode(&bytes).unwrap();
    assert_eq!(read_move_intent(&held, &source, 0).unwrap(), record);
    assert!(matches!(
        &inventory_move_intents(&held, &source).unwrap()[0],
        MoveIntentSlot::Historical(found) if found == &record
    ));
    let compare =
        || review_move_intent_contents(&held, &source, 0, &record, &Cancellation::default());

    match phase.as_str() {
        "offline" => {
            assert_eq!(identity(&target).device, identity(&root).device);
            assert!(!target_file.exists());
            assert!(matches!(
                compare(),
                Err(ContentVerifyError::SelectionChanged)
            ));
        }
        "reconnected" => {
            assert_eq!(identity(&target), record.destination_parent);
            assert_ne!(held.identity().device, identity(&target).device);
            assert_eq!(compare().unwrap(), ContentMatch::Equal);
            assert_eq!(fs::read(&target_file).unwrap(), data);
            assert_eq!(identity(&target_file), record.destination_file);
        }
        _ => panic!("unknown fixture phase"),
    }
    assert_eq!(fs::read(&source_file).unwrap(), data);
    assert_eq!(identity(&source_file), record.source_file);
    assert_eq!(fs::read(&private_record).unwrap(), bytes);
    assert!(!source.join(".jwm-files-move-v1/01").exists());
}
