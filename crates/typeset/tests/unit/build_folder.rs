use std::path::{Path, PathBuf};

use typeset::latex::fork::{BuildFolder, ForkError};

#[test]
fn a_build_folder_must_be_absolute() {
    assert!(matches!(
        BuildFolder::new(PathBuf::from("target/out")),
        Err(ForkError::RelativeFolder { .. })
    ));
    let folder = BuildFolder::new(PathBuf::from("/cache/edt/latex")).unwrap();
    assert_eq!(&*folder.child("0123"), Path::new("/cache/edt/latex/0123"));
}
