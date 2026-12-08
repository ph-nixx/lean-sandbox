use core::fmt;
use std::{
    error::Error,
    sync::{Arc, Mutex},
};

use crate::id_allocator::AllocError::OutOfIds;

pub trait IdAllocator: Send + Sync {
    fn alloc(&self) -> Result<u32, AllocError>;
    fn free(&self, id: u32);
}

#[derive(Debug)]
pub enum AllocError {
    OutOfIds { max: u32 },
}

impl fmt::Display for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutOfIds { max } => write!(f, "all {max} IDs are allocated"),
        }
    }
}

impl std::error::Error for AllocError {}

pub struct LockingFreeStack {
    state: Mutex<State>,
    max: u32,
}

struct State {
    last: u32,
    free_stack: Vec<u32>,
}

impl LockingFreeStack {
    pub fn new(max: u32, cap: u32) -> LockingFreeStack {
        let state = Mutex::new(State {
            last: 0,
            free_stack: Vec::with_capacity(cap as usize),
        });
        LockingFreeStack { state, max }
    }
}

impl IdAllocator for LockingFreeStack {
    fn alloc(&self) -> Result<u32, AllocError> {
        let mut lock = self.state.lock().unwrap();
        if !lock.free_stack.is_empty() {
            return Ok(lock.free_stack.pop().unwrap());
        }

        if lock.last < self.max {
            lock.last += 1;
            return Ok(lock.last);
        }
        Err(AllocError::OutOfIds { max: self.max })
    }

    fn free(&self, id: u32) {
        let mut lock = self.state.lock().unwrap();
        lock.free_stack.push(id);
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn locking_free_stack_sanity_checks() {
        let a = LockingFreeStack::new(2, 2);
        assert!(a.alloc().unwrap() == 1);
        assert!(a.alloc().unwrap() == 2);
        assert!(a.alloc().is_err(), "expected an AllocError");

        a.free(2);
        a.free(1);
        assert!(a.alloc().unwrap() == 1);
        assert!(a.alloc().unwrap() == 2);
        assert!(a.alloc().is_err(), "expected an AllocError");
    }
}
