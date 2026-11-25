use std::collections::HashMap;
use std::path::{Path, PathBuf};

use model::latex::sources::{Class, TexFile, mains_of, scan, source};

fn files(entries: &[(&str, &str)]) -> HashMap<PathBuf, TexFile> {
    (entries.iter())
        .map(|(path, text)| (PathBuf::from(path), scan(text)))
        .collect()
}

#[test]
fn a_scan_finds_the_class_and_the_inputs_outside_comments() {
    let tex = scan(
        "\\documentclass[11pt]{article}\n\\input{overview}\n% \\input{old}\n\\include {chapters/one}\n\\input plain\n100\\% \\input{after-percent}\n\\includegraphics{figure}\n\\inputencoding{utf8}\n",
    );
    assert_eq!(tex.class, Class::Main);
    assert_eq!(
        tex.inputs,
        ["overview", "chapters/one", "plain", "after-percent"]
    );
}

#[test]
fn a_subfile_names_its_main() {
    let tex = scan("\\documentclass[../main.tex]{subfiles}\n\\begin{document}\nText.\n");
    assert_eq!(
        tex.class,
        Class::Subfile {
            main: "../main.tex".into()
        }
    );
    assert_eq!(scan("Only a chapter.\n").class, Class::Part);
}

#[test]
fn a_part_belongs_to_the_mains_that_reach_it() {
    let files = files(&[
        (
            "/p/thesis.tex",
            "\\documentclass{book}\n\\include{parts/intro}\n",
        ),
        ("/p/parts/intro.tex", "\\input{parts/shared}\n"),
        ("/p/parts/shared.tex", "Shared text.\n"),
        (
            "/p/slides.tex",
            "\\documentclass{beamer}\n\\input{parts/shared}\n",
        ),
        (
            "/p/other/notes.tex",
            "\\documentclass{article}\n\\input{shared}\n",
        ),
    ]);
    assert_eq!(
        mains_of(Path::new("/p/parts/intro.tex"), &files),
        [PathBuf::from("/p/thesis.tex")]
    );
    assert_eq!(
        mains_of(Path::new("/p/parts/shared.tex"), &files),
        [
            PathBuf::from("/p/slides.tex"),
            PathBuf::from("/p/thesis.tex")
        ],
        "inputs resolve against the main's folder, not the including file's"
    );
    assert!(mains_of(Path::new("/p/orphan.tex"), &files).is_empty());
}

#[test]
fn a_source_prefers_the_tex_file_then_the_name_as_written() {
    let exists = |path: &Path| path == Path::new("/p/data.txt") || path == Path::new("/p/a.tex");
    assert_eq!(
        source(Path::new("/p/sub"), "../a", exists),
        Some(PathBuf::from("/p/a.tex"))
    );
    assert_eq!(
        source(Path::new("/p"), "data.txt", exists),
        Some(PathBuf::from("/p/data.txt"))
    );
    assert_eq!(source(Path::new("/p"), "missing", exists), None);
}
