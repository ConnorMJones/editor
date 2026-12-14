use model::history::{Edited, HistoryError};

#[derive(Debug, PartialEq)]
struct Refused;

fn push(value: u32) -> impl FnOnce(&mut Vec<u32>) -> Result<(), Refused> {
    move |values| {
        values.push(value);
        Ok(())
    }
}

#[test]
fn undo_returns_to_the_saved_revision() {
    let mut edited = Edited::new(Vec::new());
    let saved = edited.revision();
    edited.try_step(push(1)).unwrap();
    let first = edited.revision();
    edited.try_step(push(2)).unwrap();
    assert_eq!(edited.get(), &[1, 2]);
    assert_eq!(edited.undo(), Ok(first));
    assert_eq!(edited.undo(), Ok(saved));
    assert!(edited.get().is_empty());
    assert_eq!(edited.undo(), Err(HistoryError::NothingToUndo));
    assert_eq!(edited.redo(), Ok(first));
    assert_eq!(edited.get(), &[1]);
}

#[test]
fn a_new_change_drops_what_could_be_redone() {
    let mut edited = Edited::new(Vec::new());
    edited.try_step(push(1)).unwrap();
    edited.undo().unwrap();
    edited.step(|values| values.push(2));
    assert_eq!(edited.redo(), Err(HistoryError::NothingToRedo));
    assert_eq!(edited.get(), &[2]);
}

#[test]
fn a_refused_change_leaves_the_state_and_revision_alone() {
    let mut edited = Edited::new(vec![7]);
    let before = edited.revision();
    let refused = edited.try_step(|values: &mut Vec<u32>| {
        values.clear();
        Err::<(), _>(Refused)
    });
    assert_eq!(refused, Err(Refused));
    assert_eq!(edited.get(), &[7]);
    assert_eq!(edited.revision(), before);
    assert_eq!(edited.undo(), Err(HistoryError::NothingToUndo));
}

#[test]
fn a_replaced_state_is_one_undoable_step() {
    let mut edited = Edited::new(vec![1]);
    let before = edited.revision();
    let after = edited.replace(vec![2, 3]);
    assert_ne!(after, before);
    assert_eq!(edited.undo(), Ok(before));
    assert_eq!(edited.get(), &[1]);
}
