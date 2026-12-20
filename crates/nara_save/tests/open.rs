#![cfg(any(unix, windows))]
use nara_reflect::Schema;
use nara_save::{SaveError, SaveLifecycleEvent, SaveLimits, SaveManager, SavePersistence};
use std::fs;

#[derive(Debug, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "test.Harbor", version = 1, transparent)]
struct Harbor(Vec<u8>);

type Saves = SaveManager<Harbor>;

#[test]
fn fresh_directory_and_failed_opens_preserve_both_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("harbor/saves");
    let limits = SaveLimits::new(64, 8).unwrap();
    let mut manager = Saves::open_in_dir(&path, "west", limits).unwrap();
    assert_eq!(manager.readiness().persistence, SavePersistence::Durable);
    assert!(manager.readiness().is_ready());
    assert!(path.is_dir() && manager.is_ready("west"));
    assert_eq!(manager.snapshot("west"), None);
    let slot = manager.get_mut("west").unwrap();
    let small = Harbor(vec![1]);
    let latest = Harbor(vec![1, 2, 3]);
    slot.checkpoint_blocking(Harbor(small.0.clone())).unwrap();
    slot.checkpoint_blocking(Harbor(latest.0.clone())).unwrap();
    let key = slot.key().clone();
    let receipt = slot.last_receipt().unwrap();
    assert!(
        matches!(manager.drain_events().collect::<Vec<_>>().as_slice(),
        [SaveLifecycleEvent::Ready(_), SaveLifecycleEvent::Committed(_, first), SaveLifecycleEvent::Ready(_),
         SaveLifecycleEvent::Committed(_, second), SaveLifecycleEvent::Ready(_)]
        if second == &receipt.revision && first.revision + 1 == second.revision)
    );
    drop(manager);
    let file = path.join(format!("{}.slot.nsav", blake3::hash(b"west")));
    let mut bytes = fs::read(&file).unwrap();
    for tight in [
        SaveLimits::new(64, 1).unwrap(),
        SaveLimits::new(2, 8).unwrap(),
    ] {
        assert!(matches!(
            Saves::open_in_dir(&path, "west", tight),
            Err(SaveError::ElementBudgetExceeded { .. } | SaveError::PayloadTooLarge(_))
        ));
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
    assert_eq!(
        Saves::open_in_dir(&path, "west", limits)
            .unwrap()
            .snapshot("west"),
        Some(&latest)
    );
    let copies: Vec<_> = bytes
        .windows(4)
        .enumerate()
        .filter_map(|(i, b)| (b == b"NSAV").then_some(i))
        .collect();
    assert_eq!(copies.len(), 2);
    bytes[copies[0] + 64] ^= 1;
    fs::write(&file, &bytes).unwrap();
    let mut recovered = Saves::open_in_dir_default(&path, "west").unwrap();
    assert_eq!(recovered.snapshot("west"), Some(&small));
    assert_eq!(
        recovered.drain_events().collect::<Vec<_>>(),
        [
            SaveLifecycleEvent::Recovered(key.clone()),
            SaveLifecycleEvent::Ready(key)
        ]
    );
    bytes[copies[1] + 64] ^= 1;
    fs::write(&file, &bytes).unwrap();
    assert!(matches!(
        Saves::open_in_dir_default(&path, "west"),
        Err(SaveError::Corrupt { .. })
    ));
    assert_eq!(fs::read(file).unwrap(), bytes);
}

#[test]
fn validates_before_creating_and_reports_path_errors() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("blocked");
    assert!(matches!(
        Saves::open_in_dir_default(&path, "../escape"),
        Err(SaveError::InvalidSlot(_))
    ));
    let invalid = SaveLimits {
        max_payload_bytes: usize::MAX,
        ..Default::default()
    };
    assert!(matches!(
        Saves::open_in_dir(&path, "west", invalid),
        Err(SaveError::InvalidLimits)
    ));
    assert!(!path.exists());
    fs::write(&path, b"busy").unwrap();
    assert!(matches!(
        Saves::open_in_dir_default(&path, "west"),
        Err(SaveError::UnsafePath(_) | SaveError::Io { .. })
    ));
}

#[test]
fn directory_probe_respects_effective_create_rights_and_leaves_no_files() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let original = fs::metadata(path).unwrap().permissions();
    let mut restricted = original.clone();
    restricted.set_readonly(true);
    fs::set_permissions(path, restricted).unwrap();
    // Windows directory attributes and privileged Unix accounts may still allow creation.
    let probe = path.join("control");
    let control = fs::File::create_new(&probe).map(drop);
    let opened = Saves::open_in_dir_default(path, "west");
    fs::set_permissions(path, original).unwrap();
    match control {
        Ok(()) => {
            fs::remove_file(probe).unwrap();
            assert!(opened.is_ok());
        }
        Err(e) => {
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(matches!(opened, Err(SaveError::PermissionDenied)));
        }
    }
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);
}
