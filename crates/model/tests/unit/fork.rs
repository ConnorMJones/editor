use std::collections::HashMap;
use std::path::{Path, PathBuf};

use model::latex::fork::{
    Checkpoint, CheckpointId, Digest, Mark, PageCount, Read, Seen, UnsavedCopy, UnsavedFiles,
    newest_valid,
};

fn open(file: &str, text: &str, offset: usize) -> Read {
    Read {
        file: PathBuf::from(file),
        seen: Seen::Open {
            offset: offset as u64,
            digest: Digest::of(&text.as_bytes()[..offset]),
        },
    }
}

fn closed(file: &str, text: &str) -> Read {
    Read {
        file: PathBuf::from(file),
        seen: Seen::Closed {
            digest: Digest::of(text.as_bytes()),
        },
    }
}

#[test]
fn the_digest_adds_one_byte_at_a_time() {
    let bytes = b"\\documentclass{article}";
    let stepped = bytes
        .iter()
        .fold(Digest::EMPTY, |digest, byte| digest.add(*byte));
    assert_eq!(stepped, Digest::of(bytes));
    assert_ne!(Digest::of(b"ab"), Digest::of(b"ba"));
}

#[test]
fn an_open_file_holds_while_its_read_prefix_is_unchanged() {
    let read = open("main.tex", "one\ntwo\nthree\n", 8);
    assert!(read.still(Some(b"one\ntwo\nTHREE\n")));
    assert!(read.still(Some(b"one\ntwo\n")));
    assert!(!read.still(Some(b"one\nTWO\nthree\n")));
    assert!(!read.still(Some(b"one\n")));
}

#[test]
fn a_closed_file_holds_only_while_all_of_it_is_unchanged() {
    let read = closed("main.aux", "\\relax\n");
    assert!(read.still(Some(b"\\relax\n")));
    assert!(!read.still(Some(b"\\relax\n\\newlabel{a}{{1}{1}}\n")));
}

#[test]
fn the_newest_checkpoint_whose_reads_hold_wins() {
    let before = "\\documentclass{article}\n\\begin{document}\nA.\n\nB.\n\nC.\n";
    let after = "\\documentclass{article}\n\\begin{document}\nA.\n\nB!\n\nC.\n";
    let at = |id: u64, offset: usize| Checkpoint {
        id: CheckpointId(id),
        at: Mark::Page(PageCount(id as u32)),
        reads: vec![closed("main.aux", ""), open("main.tex", before, offset)],
    };
    let changed = before.find("B.").unwrap();
    let checkpoints = [at(1, changed - 4), at(2, changed), at(3, changed + 4)];
    let files: HashMap<&Path, &str> =
        HashMap::from([(Path::new("main.tex"), after), (Path::new("main.aux"), "")]);
    let mut read = |path: &Path| files.get(path).map(|text| text.as_bytes().to_vec());
    assert_eq!(newest_valid(&checkpoints, &mut read), Some(CheckpointId(2)));
    let mut aux_changed = |path: &Path| match path.to_str() {
        Some("main.aux") => Some(b"\\relax\n".to_vec()),
        _ => files.get(path).map(|text| text.as_bytes().to_vec()),
    };
    assert_eq!(newest_valid(&checkpoints, &mut aux_changed), None);
}

#[test]
fn unsaved_files_name_the_copy_of_an_original() {
    let unsaved = UnsavedFiles(vec![UnsavedCopy {
        original: PathBuf::from("/p/chapter.tex"),
        copy: PathBuf::from("/o/edt-unsaved/chapter.tex"),
    }]);
    assert_eq!(
        unsaved.copy_of(Path::new("/p/chapter.tex")),
        Some(Path::new("/o/edt-unsaved/chapter.tex"))
    );
    assert_eq!(unsaved.copy_of(Path::new("/p/main.tex")), None);
}

#[test]
fn an_absent_file_holds_only_while_it_stays_absent() {
    let read = Read {
        file: PathBuf::from("/o/main.aux"),
        seen: Seen::Absent,
    };
    assert!(read.still(None));
    assert!(!read.still(Some(b"\\relax\n")));
    assert!(!closed("main.aux", "\\relax\n").still(None));
}
