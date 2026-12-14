use std::collections::VecDeque;

pub const KEPT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Revision(u64); // private: each state gets a new number. A made-up number can match the saved state by mistake.

#[derive(Clone, Debug)]
pub struct Edited<D> {
    // private: undo and the saved check use these fields together. A change to one field alone restores the wrong state or shows a changed file as saved.
    current: D,
    revision: Revision,
    next: u64,
    past: VecDeque<(D, Revision)>,
    future: Vec<(D, Revision)>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HistoryError {
    #[error("nothing to undo")]
    NothingToUndo,
    #[error("nothing to redo")]
    NothingToRedo,
}

impl<D: Clone> Edited<D> {
    pub fn new(current: D) -> Edited<D> {
        Edited {
            current,
            revision: Revision(0),
            next: 1,
            past: VecDeque::new(),
            future: Vec::new(),
        }
    }

    pub fn get(&self) -> &D {
        &self.current
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    // A refused change leaves everything as it was.
    pub fn try_step<R, E>(&mut self, change: impl FnOnce(&mut D) -> Result<R, E>) -> Result<R, E> {
        let before = self.current.clone();
        match change(&mut self.current) {
            Ok(done) => {
                self.advance(before);
                Ok(done)
            }
            Err(error) => {
                self.current = before;
                Err(error)
            }
        }
    }

    pub fn step<R>(&mut self, change: impl FnOnce(&mut D) -> R) -> R {
        let before = self.current.clone();
        let done = change(&mut self.current);
        self.advance(before);
        done
    }

    pub fn replace(&mut self, current: D) -> Revision {
        let before = std::mem::replace(&mut self.current, current);
        self.advance(before)
    }

    fn advance(&mut self, before: D) -> Revision {
        self.past.push_back((before, self.revision));
        while self.past.len() > KEPT {
            self.past.pop_front();
        }
        self.future.clear();
        self.revision = Revision(self.next);
        self.next += 1;
        self.revision
    }

    pub fn undo(&mut self) -> Result<Revision, HistoryError> {
        let (earlier, revision) = self.past.pop_back().ok_or(HistoryError::NothingToUndo)?;
        let current = std::mem::replace(&mut self.current, earlier);
        self.future.push((current, self.revision));
        self.revision = revision;
        Ok(revision)
    }

    pub fn redo(&mut self) -> Result<Revision, HistoryError> {
        let (later, revision) = self.future.pop().ok_or(HistoryError::NothingToRedo)?;
        let current = std::mem::replace(&mut self.current, later);
        self.past.push_back((current, self.revision));
        self.revision = revision;
        Ok(revision)
    }
}
