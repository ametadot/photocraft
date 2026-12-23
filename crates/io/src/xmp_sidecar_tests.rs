#![allow(clippy::unwrap_used)]

use super::*;

const OLD: &[u8] = b"<x><rdf:RDF><old>as another program left it</old></rdf:RDF></x>\n";
const NEW: &[u8] = b"<x><rdf:RDF><new>with the settings merged into it, and longer than before</new></rdf:RDF></x>\n";
const OTHER: &[u8] = b"<x><rdf:RDF><other>written by another program</other></rdf:RDF></x>\n";

/// A fresh folder holding `IMG.xmp` with [`OLD`], and a backup folder inside it.
fn folder(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("photocraft-xmp-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let sidecar = dir.join("IMG.xmp");
    fs::write(&sidecar, OLD).unwrap();
    let backups = dir.join("backups");
    create_private(&backups).unwrap();
    (dir, sidecar, backups)
}

/// The files in `dir` whose name ends in `suffix`.
fn files(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
    entries.filter(|path| path.to_string_lossy().ends_with(suffix)).collect()
}

/// Records a pending write on the sidecar as [`update`] would.
fn pending(sidecar: &Path, backups: &Path, original: &[u8], intended: &[u8]) -> Vec<u8> {
    let destination = Destination::new(sidecar, backups);
    let record = destination.pending(identity_at(sidecar).unwrap(), original, intended);
    fs::write(&destination.backup, &record).unwrap();
    record
}

/// Nothing is recovered or written, and the file and the record stay as they are.
fn assert_conflict(sidecar: &Path, backups: &Path, record: &[u8], name: &str) {
    let backup = Destination::new(sidecar, backups).backup;
    let current = fs::read(sidecar).unwrap();
    for _restart in 0..2 {
        assert!(recover(sidecar, backups).is_err(), "{name}");
    }
    assert!(update(sidecar, &current, NEW, backups).is_err(), "{name}");
    assert_eq!(fs::read(sidecar).unwrap(), current, "{name}");
    assert_eq!(fs::read(backup).unwrap(), record, "{name}");
}

#[test]
fn an_update_keeps_the_file_and_its_creation_time() {
    let (dir, sidecar, backups) = folder("identity");
    let file = identity_at(&sidecar).unwrap();
    let created = fs::metadata(&sidecar).unwrap().created().ok();
    for new in [NEW, OLD, NEW] {
        let old = fs::read(&sidecar).unwrap();
        update(&sidecar, &old, new, &backups).unwrap();
        assert_eq!(fs::read(&sidecar).unwrap(), new);
        assert_eq!(identity_at(&sidecar).unwrap(), file, "written into, not replaced");
    }
    assert_eq!(fs::metadata(&sidecar).unwrap().created().ok(), created);
    assert_eq!(files(&backups, "").len(), 1, "only the claim is left");
    assert_eq!(files(&dir, "").len(), 2, "one sidecar and the backup folder");
    fs::remove_dir_all(&dir).unwrap();
}

/// The write empties the file first, so what a cut-off one leaves is a start of the new bytes. Only
/// a whole version is settled; every other cut is left for the user.
#[test]
fn every_cut_point_of_a_write_keeps_the_file_and_both_versions() {
    let (dir, sidecar, backups) = folder("cuts");
    let backup = Destination::new(&sidecar, &backups).backup;
    for (old, new) in [(OLD, NEW), (NEW, OLD)] {
        for written in 0..=new.len() {
            let current = &new[..written];
            fs::write(&sidecar, old).unwrap();
            let record = pending(&sidecar, &backups, old, new);
            fs::write(&sidecar, current).unwrap();
            if current != old && current != new {
                assert_conflict(&sidecar, &backups, &record, &written.to_string());
                fs::remove_file(&backup).unwrap();
                continue;
            }
            recover(&sidecar, &backups).unwrap();
            assert_eq!(fs::read(&sidecar).unwrap(), current, "{written}");
            assert!(!backup.exists());
        }
        // Cut off before the first byte changed: the unsaved version is set aside.
        fs::write(&sidecar, old).unwrap();
        let record = pending(&sidecar, &backups, old, new);
        recover(&sidecar, &backups).unwrap();
        assert_eq!(fs::read(&sidecar).unwrap(), old);
        assert!(!backup.exists());
        let kept = files(&backups, ".kept");
        assert!(kept.iter().any(|path| fs::read(path).unwrap() == record));
        for path in kept {
            fs::remove_file(path).unwrap();
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// A packet of RDF on its own, followed by a comment that names its closing tag. Another program
/// removes the comment: the file is a complete, valid packet and also a start of what was written.
/// An emptied file is a start of every packet. Neither is written over.
#[test]
fn another_programs_shortening_or_emptying_is_not_undone() {
    let (dir, sidecar, backups) = folder("shortened");
    let packet = |value: u8| format!("<rdf:RDF><d v=\"{value}\"/></rdf:RDF>").into_bytes();
    let theirs = packet(2);
    let intended = [theirs.as_slice(), b"<!-- </rdf:RDF> -->"].concat();
    let backup = Destination::new(&sidecar, &backups).backup;
    for current in [theirs.as_slice(), b""] {
        fs::write(&sidecar, packet(1)).unwrap();
        let record = pending(&sidecar, &backups, &packet(1), &intended);
        fs::write(&sidecar, current).unwrap();
        assert_conflict(&sidecar, &backups, &record, "shortened");
        assert_eq!(fs::read(&sidecar).unwrap(), current);
        fs::remove_file(&backup).unwrap();
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_edit_that_looks_like_a_torn_write_is_not_undone() {
    let (dir, sidecar, backups) = folder("splice");
    let packet = |rating: u8, label: &str| format!("<x><rdf:RDF><d Rating=\"{rating}\" Label=\"{label}\"/></rdf:RDF></x>").into_bytes();
    let (original, intended, theirs) = (packet(1, "Red"), packet(2, "Tan"), packet(2, "Red"));
    fs::write(&sidecar, &original).unwrap();
    let record = pending(&sidecar, &backups, &original, &intended);
    fs::write(&sidecar, &theirs).unwrap();
    assert_conflict(&sidecar, &backups, &record, "a valid edit");
    let message = recover(&sidecar, &backups).unwrap_err().to_string();
    assert!(message.contains("move ") && !message.contains("delete"), "{message}");
    // Both versions can be opened as they are.
    let copy = |suffix| fs::read(&files(&backups, suffix)[0]).unwrap();
    assert_eq!((copy(".original.xmp"), copy(".unsaved.xmp")), (original, intended));
    // Mixes of blocks and lost blocks are not guessed at either.
    fs::remove_file(&Destination::new(&sidecar, &backups).backup).unwrap();
    for current in [[&NEW[..20], &OLD[20..]].concat(), vec![0; NEW.len()], [&NEW[..20], &[0; 8]].concat()] {
        fs::write(&sidecar, OLD).unwrap();
        let record = pending(&sidecar, &backups, OLD, NEW);
        fs::write(&sidecar, &current).unwrap();
        assert_conflict(&sidecar, &backups, &record, "mixed");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn another_file_with_the_same_bytes_is_not_taken_for_the_one_written() {
    let (dir, sidecar, backups) = folder("replaced");
    for bytes in [OLD, NEW, &NEW[..20]] {
        fs::write(&sidecar, OLD).unwrap();
        let record = pending(&sidecar, &backups, OLD, NEW);
        let replacement = dir.join("replacement");
        fs::write(&replacement, bytes).unwrap();
        fs::rename(&replacement, &sidecar).unwrap();
        assert_conflict(&sidecar, &backups, &record, "replaced");
        fs::remove_file(&Destination::new(&sidecar, &backups).backup).unwrap();
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_record_is_acted_on_only_when_all_of_it_checks_out() {
    let (dir, sidecar, backups) = folder("integrity");
    let destination = Destination::new(&sidecar, &backups);
    let id = identity_at(&sidecar).unwrap();
    let whole = destination.pending(id, OLD, NEW);
    // One changed byte anywhere (lengths kept), a cut record, another sidecar's record.
    let flipped = (0..whole.len()).map(|at| {
        let mut record = whole.clone();
        record[at] ^= 1;
        record
    });
    let another = Destination::new(&dir.join("OTHER.xmp"), &backups);
    let others = [whole[..whole.len() - 1].to_vec(), another.pending(id, OLD, NEW), another.committed(), b"not a record".to_vec()];
    for record in flipped.chain(others) {
        for current in [&NEW[..20], OLD, NEW] {
            fs::write(&sidecar, current).unwrap();
            fs::write(&destination.backup, &record).unwrap();
            assert!(recover(&sidecar, &backups).is_err());
            assert_eq!(fs::read(&sidecar).unwrap(), current);
            assert_eq!(fs::read(&destination.backup).unwrap(), record);
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_verified_write_is_never_undone() {
    let (dir, sidecar, backups) = folder("committed");
    // Cut off between recording the outcome and removing the copy; edited again since.
    fs::write(&sidecar, &NEW[..20]).unwrap();
    let destination = Destination::new(&sidecar, &backups);
    fs::write(&destination.backup, destination.committed()).unwrap();
    recover(&sidecar, &backups).unwrap();
    assert!(!destination.backup.exists());
    assert_eq!(fs::read(&sidecar).unwrap(), &NEW[..20]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn what_cannot_be_attributed_is_kept_and_blocks_writing() {
    let (dir, sidecar, backups) = folder("conflicts");
    let destination = Destination::new(&sidecar, &backups);
    let raw = dir.join("IMG.CR2").to_string_lossy().into_owned();
    let id = identity_at(&sidecar).unwrap();
    let mut cases = vec![("another program's change", id, OTHER)];
    for (at, name) in ["another volume", "another file number", "another creation time"].into_iter().enumerate() {
        let mut other = id;
        other[at] = other[at].wrapping_add(1);
        cases.push((name, other, &NEW[..20]));
    }
    for (name, id, current) in cases {
        let record = destination.pending(id, OLD, NEW);
        fs::write(&destination.backup, &record).unwrap();
        fs::write(&sidecar, current).unwrap();
        assert!(recover_raw(&raw, &backups).is_err(), "{name}");
        assert_conflict(&sidecar, &backups, &record, name);
    }
    // A sidecar gone meanwhile is not to be replaced by a new one, however its name was spelled.
    pending(&sidecar, &backups, OLD, NEW);
    fs::remove_file(&sidecar).unwrap();
    assert!(recover_raw(&raw, &backups).is_err());
    assert!(recover(&dir.join("IMG.XMP"), &backups).is_err());
    assert!(destination.backup.exists() && !sidecar.exists());
    // The user's way out.
    fs::rename(&destination.backup, dir.join("moved away")).unwrap();
    recover_raw(&raw, &backups).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_save_whose_outcome_or_cleanup_fails_is_not_reported_as_done() {
    for failing in [Step::Written, Step::Recorded] {
        let (dir, sidecar, backups) = folder(&format!("fault-{failing:?}"));
        let result = update_at(&sidecar, OLD, NEW, &backups, |step, _| if step == failing { Err(io::Error::other("injected")) } else { Ok(()) });
        let error = result.unwrap_err();
        assert!(error.to_string().contains("injected"), "{failing:?}");
        assert_eq!(write_state(&error), WriteState::Verified, "{failing:?}");
        assert_eq!(fs::read(&sidecar).unwrap(), NEW);
        assert_eq!(files(&backups, ".xmpbak").len(), 1, "{failing:?}");
        recover(&sidecar, &backups).unwrap();
        assert!(files(&backups, ".xmpbak").is_empty());
        assert_eq!(fs::read(&sidecar).unwrap(), NEW);
        fs::remove_dir_all(&dir).unwrap();
    }
    // A backup that is not the one this save made is left alone.
    let (dir, sidecar, backups) = folder("fault-owner");
    let backup = Destination::new(&sidecar, &backups).backup;
    let result = update_at(&sidecar, OLD, NEW, &backups, |step, _| match step {
        Step::Written => fs::write(&backup, b"not this save's"),
        _ => Ok(()),
    });
    assert!(result.is_err());
    assert_eq!(fs::read(&backup).unwrap(), b"not this save's");
    fs::remove_dir_all(&dir).unwrap();
}

/// A lookup or read-back that fails after the write, or other bytes in the same file, leaves the write unverified: the
/// backup stays, and the next save settles it from what the file holds before anything else is written.
#[test]
fn a_write_that_cannot_be_checked_is_unknown_and_keeps_the_backup() {
    for (tag, failing, corrupt) in [("identify", Step::Identify, false), ("read", Step::ReadBack, false), ("mismatch", Step::ReadBack, true)] {
        let (dir, sidecar, backups) = folder(&format!("unverified-{tag}"));
        let result = update_at(&sidecar, OLD, NEW, &backups, |step, back| {
            if step != failing {
                Ok(())
            } else if corrupt {
                back.clear();
                Ok(())
            } else {
                Err(io::Error::other("injected"))
            }
        });
        assert_eq!(write_state(&result.unwrap_err()), WriteState::Unknown, "{tag}");
        assert_eq!(files(&backups, ".xmpbak").len(), 1, "{tag}: both versions are kept");
        // A retry that still expects the old bytes does not write over what is there.
        assert!(update(&sidecar, OLD, NEW, &backups).is_err(), "{tag}");
        assert_eq!(fs::read(&sidecar).unwrap(), NEW, "{tag}");
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_second_writer_waits_until_the_outcome_and_cleanup_are_done() {
    use std::sync::Barrier;
    for stop in [Step::Written, Step::Recorded] {
        let (dir, sidecar, backups) = folder(&format!("two-{stop:?}"));
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                update_at(&sidecar, OLD, NEW, &backups, |step, _| {
                    if step == stop {
                        barrier.wait();
                        barrier.wait();
                    }
                    Ok(())
                })
            });
            barrier.wait();
            let record = fs::read(&Destination::new(&sidecar, &backups).backup).unwrap();
            let second = update(&sidecar, NEW, OTHER, &backups).map_err(|e| e.kind());
            let recovered = recover(&sidecar, &backups).map_err(|e| e.kind());
            let after = fs::read(&Destination::new(&sidecar, &backups).backup).unwrap();
            barrier.wait();
            first.join().unwrap().unwrap();
            assert_eq!(second, Err(io::ErrorKind::WouldBlock));
            assert_eq!(recovered, Err(io::ErrorKind::WouldBlock));
            assert_eq!(after, record, "{stop:?}");
        });
        update(&sidecar, NEW, OTHER, &backups).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_backup_is_not_touched_while_its_claim_is_held_even_with_the_sidecar_gone() {
    let (dir, sidecar, backups) = folder("claim-gone");
    let destination = Destination::new(&sidecar, &backups);
    fs::write(&destination.backup, destination.committed()).unwrap();
    fs::remove_file(&sidecar).unwrap();
    let claim = destination.claim().unwrap();
    assert_eq!(recover(&sidecar, &backups).map_err(|e| e.kind()), Err(io::ErrorKind::WouldBlock));
    assert!(destination.backup.exists());
    drop(claim);
    recover(&sidecar, &backups).unwrap();
    assert!(!destination.backup.exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn nothing_is_written_without_a_backup_or_a_lock() {
    let (dir, sidecar, backups) = folder("nobackup");
    // Standing in for a full disk: the backup can't be stored.
    fs::remove_dir(&backups).unwrap();
    fs::write(&backups, b"a file where the folder should be").unwrap();
    assert!(update(&sidecar, OLD, NEW, &backups).is_err());
    assert_eq!(fs::read(&sidecar).unwrap(), OLD);
    assert!(locked(Err(TryLockError::Error(io::ErrorKind::Unsupported.into()))).is_err());
    assert!(locked(Err(TryLockError::WouldBlock)).is_err());
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn a_linked_sidecar_is_not_written() {
    let (dir, sidecar, backups) = folder("links");
    let other = dir.join("other");
    fs::hard_link(&sidecar, &other).unwrap();
    assert!(update(&sidecar, OLD, NEW, &backups).is_err(), "hard link");
    // Making a symbolic link takes a privilege on Windows.
    #[cfg(unix)]
    {
        fs::remove_file(&sidecar).unwrap();
        std::os::unix::fs::symlink(&other, &sidecar).unwrap();
        assert!(update(&sidecar, OLD, NEW, &backups).is_err(), "symbolic link");
    }
    assert_eq!(fs::read(&other).unwrap(), OLD);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_refusal_before_writing_says_nothing_was_written() {
    let (dir, sidecar, backups) = folder("untouched");
    // The file holds the new bytes already, by another hand: that is no write of this one.
    fs::write(&sidecar, NEW).unwrap();
    assert_eq!(write_state(&update(&sidecar, OLD, NEW, &backups).unwrap_err()), WriteState::Untouched);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_changed_read_only_or_locked_file_is_not_written() {
    let (dir, sidecar, backups) = folder("refused");
    assert!(update(&sidecar, b"what was read earlier", NEW, &backups).is_err(), "changed since it was read");
    assert_eq!(fs::read(&sidecar).unwrap(), OLD);

    let writable = fs::metadata(&sidecar).unwrap().permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&sidecar, read_only).unwrap();
    let refused = update(&sidecar, OLD, NEW, &backups);
    fs::set_permissions(&sidecar, writable).unwrap();
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&sidecar).unwrap(), OLD);

    let held = open_locked(&sidecar).unwrap();
    assert!(update(&sidecar, OLD, NEW, &backups).is_err(), "locked");
    drop(held);
    assert_eq!(fs::read(&sidecar).unwrap(), OLD);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_sidecar_there_is_found_under_its_other_names() {
    let (dir, sidecar, _) = folder("names");
    let raw = dir.join("IMG.CR2").to_string_lossy().into_owned();
    let found = |raw: &str| find(raw).unwrap().map(|path| fs::read(path).unwrap());
    assert_eq!(found(&raw), Some(OLD.to_vec()));
    for name in ["IMG.XMP", "IMG.CR2.xmp"] {
        let other = dir.join(name);
        fs::rename(&sidecar, &other).unwrap();
        assert_eq!(found(&raw), Some(OLD.to_vec()), "{name}");
        fs::rename(&other, &sidecar).unwrap();
    }
    fs::remove_file(&sidecar).unwrap();
    assert_eq!(found(&raw), None);
    fs::remove_dir_all(&dir).unwrap();
}
