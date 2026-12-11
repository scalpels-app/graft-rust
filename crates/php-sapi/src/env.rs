//! `putenv()` and `getenv()` that never touch the process environment.
//!
//! The process environment is shared by every PHP thread and by the Rust
//! server, and `putenv()` isn't safe to call while other threads read it.
//! Laravel calls it while loading `.env`. As in FrankenPHP, `putenv()` writes to
//! a table that belongs to the current request instead, and `getenv()` reads
//! that table first, then the process environment.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;

use ext_php_rs::args::Arg;
use ext_php_rs::ffi::{ext_php_rs_compiler_globals, zend_function, zend_hash_str_find};
use ext_php_rs::flags::DataType;
use ext_php_rs::types::{ZendHashTable, Zval};
use ext_php_rs::zend::ExecuteData;

thread_local! {
    /// This thread's request's changes: `None` for a variable it unset.
    static CHANGES: RefCell<HashMap<String, Option<String>>> = RefCell::new(HashMap::new());
}

/// Forgets the previous request's `putenv()` calls on this thread.
pub(crate) fn reset() {
    CHANGES.with_borrow_mut(HashMap::clear);
}

/// Points PHP's `putenv` and `getenv` at the functions below. Runs once, after
/// PHP has started; the function table is shared by every thread.
pub(crate) fn install() {
    let table = unsafe { (*ext_php_rs_compiler_globals()).function_table };
    if table.is_null() {
        return;
    }
    for (name, handler) in [("putenv", putenv as Handler), ("getenv", getenv as Handler)] {
        let key = CString::new(name).unwrap();
        unsafe {
            let entry = zend_hash_str_find(table, key.as_ptr(), name.len());
            if entry.is_null() {
                tracing::warn!(target: "php", "PHP has no built-in {name}() to replace");
                continue;
            }
            let function = (*entry).value.ptr.cast::<zend_function>();
            (*function).internal_function.handler = Some(handler);
        }
    }
}

type Handler = unsafe extern "C" fn(*mut ExecuteData, *mut Zval);

unsafe extern "C" fn putenv(execute_data: *mut ExecuteData, retval: *mut Zval) {
    let (execute_data, retval) = unsafe { (&mut *execute_data, &mut *retval) };
    let mut assignment = Arg::new("assignment", DataType::String);
    if execute_data.parser().arg(&mut assignment).parse().is_err() {
        return;
    }
    let Some(assignment) = assignment.val::<String>() else {
        retval.set_bool(false);
        return;
    };
    let (name, value) = match assignment.split_once('=') {
        Some((name, value)) => (name, Some(value.to_owned())),
        None => (assignment.as_str(), None),
    };
    if name.is_empty() {
        retval.set_bool(false);
        return;
    }
    CHANGES.with_borrow_mut(|changes| changes.insert(name.to_owned(), value));
    retval.set_bool(true);
}

unsafe extern "C" fn getenv(execute_data: *mut ExecuteData, retval: *mut Zval) {
    let (execute_data, retval) = unsafe { (&mut *execute_data, &mut *retval) };
    let mut name = Arg::new("name", DataType::String).allow_null();
    let mut local_only = Arg::new("local_only", DataType::Bool);
    if execute_data
        .parser()
        .not_required()
        .arg(&mut name)
        .arg(&mut local_only)
        .parse()
        .is_err()
    {
        return;
    }

    let Some(name) = name.val::<String>() else {
        // getenv() with no name returns the whole environment.
        let mut all: HashMap<String, String> = std::env::vars().collect();
        CHANGES.with_borrow(|changes| {
            for (name, value) in changes {
                match value {
                    Some(value) => all.insert(name.clone(), value.clone()),
                    None => all.remove(name),
                };
            }
        });
        let mut array = ZendHashTable::new();
        for (name, value) in all {
            let _ = array.insert(name.as_str(), value);
        }
        retval.set_hashtable(array);
        return;
    };

    let value = CHANGES
        .with_borrow(|changes| changes.get(&name).cloned())
        .unwrap_or_else(|| std::env::var(&name).ok());
    match value {
        Some(value) => {
            let _ = retval.set_string(&value, false);
        }
        None => retval.set_bool(false),
    }
}
