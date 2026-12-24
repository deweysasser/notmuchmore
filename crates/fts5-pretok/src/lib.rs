//! An FTS5 tokenizer named `pretok` for text that has already been tokenized.
//!
//! Tokenizing in Rust, off the writer thread, keeps word rules in safe code and
//! lets parser threads do the work. This crate only splits the result, and is
//! the one place in the project that uses `unsafe`.
//!
//! Format: every token ends with [`END`]. A token starting with [`SAME`] takes
//! the same position as the token before it.

use rusqlite::{Connection, ffi};
use std::ffi::{c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Ends every token.
pub const END: u8 = 0x1f;
/// Starts a token that shares the previous token's position.
pub const SAME: u8 = 0x1e;

type TokenCallback =
    unsafe extern "C" fn(*mut c_void, c_int, *const c_char, c_int, c_int, c_int) -> c_int;

/// One token: flags and byte range, excluding markers.
fn split(text: &[u8]) -> impl Iterator<Item = (bool, usize, usize)> + '_ {
    let mut start = 0;
    std::iter::from_fn(move || {
        while start < text.len() {
            let end = text[start..]
                .iter()
                .position(|&b| b == END)
                .map_or(text.len(), |n| start + n);
            let same = text[start] == SAME;
            let from = start + usize::from(same);
            start = end + 1;
            if from < end {
                return Some((same, from, end));
            }
        }
        None
    })
}

unsafe extern "C" fn create(
    _: *mut c_void,
    _: *mut *const c_char,
    _: c_int,
    out: *mut *mut ffi::Fts5Tokenizer,
) -> c_int {
    // SAFETY: SQLite passes a valid out-pointer. The tokenizer has no state, so
    // any non-null value works; it is never dereferenced.
    unsafe { *out = std::ptr::dangling_mut::<u64>().cast() };
    ffi::SQLITE_OK
}

unsafe extern "C" fn delete(_: *mut ffi::Fts5Tokenizer) {}

unsafe extern "C" fn tokenize(
    _: *mut ffi::Fts5Tokenizer,
    ctx: *mut c_void,
    _flags: c_int,
    text: *const c_char,
    len: c_int,
    callback: Option<TokenCallback>,
) -> c_int {
    let (Some(callback), Ok(len)) = (callback, usize::try_from(len)) else {
        return ffi::SQLITE_ERROR;
    };
    if text.is_null() || len == 0 {
        return ffi::SQLITE_OK;
    }
    // SAFETY: SQLite guarantees `text` points to `len` readable bytes for the
    // duration of this call.
    let bytes = unsafe { std::slice::from_raw_parts(text.cast::<u8>(), len) };
    catch_unwind(AssertUnwindSafe(|| {
        for (same, from, end) in split(bytes) {
            let flags = if same { ffi::FTS5_TOKEN_COLOCATED } else { 0 };
            // SAFETY: from..end lies within `bytes`; `ctx` is passed through
            // untouched, as the FTS5 API requires. Lengths fit c_int because
            // the whole text did.
            let rc = unsafe {
                callback(
                    ctx,
                    flags,
                    bytes.as_ptr().add(from).cast(),
                    (end - from) as c_int,
                    from as c_int,
                    end as c_int,
                )
            };
            if rc != ffi::SQLITE_OK {
                return rc;
            }
        }
        ffi::SQLITE_OK
    }))
    .unwrap_or(ffi::SQLITE_ERROR)
}

/// Registers the `pretok` tokenizer on a connection.
pub fn register(conn: &Connection) -> rusqlite::Result<()> {
    let check = |rc: c_int| {
        if rc == ffi::SQLITE_OK {
            Ok(())
        } else {
            Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None))
        }
    };
    // SAFETY: this is the documented way to get the fts5_api pointer. The
    // statement is finalized before `api` is used, and `api` lives as long as
    // the connection, which outlives this call.
    unsafe {
        let mut api: *mut ffi::fts5_api = std::ptr::null_mut();
        let mut stmt = std::ptr::null_mut();
        check(ffi::sqlite3_prepare_v2(
            conn.handle(),
            c"SELECT fts5(?1)".as_ptr(),
            -1,
            &mut stmt,
            std::ptr::null_mut(),
        ))?;
        let bound = check(ffi::sqlite3_bind_pointer(
            stmt,
            1,
            (&raw mut api).cast(),
            c"fts5_api_ptr".as_ptr(),
            None,
        ));
        ffi::sqlite3_step(stmt);
        ffi::sqlite3_finalize(stmt);
        bound?;
        let create_tokenizer = api
            .as_ref()
            .and_then(|a| a.xCreateTokenizer)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let mut methods = ffi::fts5_tokenizer {
            xCreate: Some(create),
            xDelete: Some(delete),
            xTokenize: Some(tokenize),
        };
        check(create_tokenizer(
            api,
            c"pretok".as_ptr(),
            std::ptr::null_mut(),
            &mut methods,
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(c: &Connection, query: &str) -> i64 {
        c.query_row("SELECT count(*) FROM t WHERE t MATCH ?", [query], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[test]
    fn tokens_positions_and_empty_input() {
        let c = Connection::open_in_memory().unwrap();
        register(&c).unwrap();
        c.execute_batch("CREATE VIRTUAL TABLE t USING fts5(a, tokenize='pretok')")
            .unwrap();
        for text in [
            "running\x1f\x1eZrun\x1ffast\x1f",
            "",
            "\x1f\x1f",
            "\x1e",
            "\x1e\x1fx",
        ] {
            c.execute("INSERT INTO t VALUES(?)", [text]).unwrap();
        }
        assert_eq!(count(&c, "\"running\x1ffast\x1f\""), 1);
        assert_eq!(count(&c, "\"Zrun\x1ffast\x1f\""), 1);
        assert_eq!(count(&c, "\"running\x1fZrun\x1f\""), 0);
        assert_eq!(count(&c, "\"x\x1f\""), 1);
    }
}
