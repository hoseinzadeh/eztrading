//! What code generation needs to know while it is inside a process: the names under which the
//! process's `static` variables are saved.

use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    /// How often each name has been declared in the process being generated.
    static NAMES: RefCell<Option<HashMap<String, usize>>> = const { RefCell::new(None) };
}

/// Leaving the process when dropped.
pub struct InProcess;

impl Drop for InProcess {
    fn drop(&mut self) {
        NAMES.with(|n| *n.borrow_mut() = None);
    }
}

pub fn enter() -> InProcess {
    NAMES.with(|n| *n.borrow_mut() = Some(HashMap::new()));
    InProcess
}

/// The saved name of a `static` declared here, if this is inside a process: the variable's name,
/// numbered when the process declares that name more than once.
pub fn slot(name: &str) -> Option<String> {
    NAMES.with(|n| {
        let mut names = n.borrow_mut();
        let count = names.as_mut()?.entry(name.to_owned()).or_insert(0);
        *count += 1;
        Some(if *count == 1 { name.to_owned() } else { format!("{name}#{count}") })
    })
}

/// Whether code is being generated for a process, which is a C++ coroutine.
pub fn in_process() -> bool {
    NAMES.with(|n| n.borrow().is_some())
}
