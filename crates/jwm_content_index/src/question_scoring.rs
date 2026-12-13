//! Use the same BM25 statistics across independently indexed source catalogs.

use crate::{Result, SEARCH_QUERY_MAX_BYTES};
use jwm_file_core::Cancellation;
use rusqlite::{Connection, OptionalExtension, ffi, types::ToSqlOutput};
use std::{
    cell::{Cell, RefCell},
    ffi::{c_int, c_void},
    ptr, slice,
};

const MAX_PHRASES: usize = SEARCH_QUERY_MAX_BYTES;
type SqliteResult<T> = std::result::Result<T, c_int>;

pub struct QuestionStatistics {
    documents: i64,
    tokens: i64,
    frequencies: Vec<i64>,
}

#[derive(Debug)]
pub struct QuestionRanking(Vec<u8>);

impl QuestionRanking {
    pub fn from_catalogs(catalogs: &[QuestionStatistics], phrases: usize) -> Result<Self> {
        if !(1..=MAX_PHRASES).contains(&phrases)
            || catalogs
                .iter()
                .any(|stats| stats.frequencies.len() != phrases)
        {
            return Err("Invalid question statistics".into());
        }
        let documents: i64 = catalogs.iter().map(|stats| stats.documents).sum();
        let tokens: i64 = catalogs.iter().map(|stats| stats.tokens).sum();
        let mut weights = Vec::with_capacity((phrases + 1) * 8);
        let average = if documents > 0 && tokens > 0 {
            tokens as f64 / documents as f64
        } else {
            1.0
        };
        weights.extend_from_slice(&average.to_le_bytes());
        for phrase in 0..phrases {
            let count: i64 = catalogs.iter().map(|stats| stats.frequencies[phrase]).sum();
            let idf = ((documents - count) as f64 + 0.5) / (count as f64 + 0.5);
            let idf = idf.ln();
            weights.extend_from_slice(&(if idf <= 0.0 { 1e-6 } else { idf }).to_le_bytes());
        }
        Ok(Self(weights))
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

struct QueryContext {
    active: RefCell<Option<Cancellation>>,
    registered: Cell<bool>,
}

pub(super) struct QueryGuard<'a> {
    db: &'a Connection,
    context: &'a QueryContext,
}

impl<'a> QueryGuard<'a> {
    pub fn new(db: &'a Connection, cancel: &Cancellation) -> Result<Self> {
        cancel.check()?;
        // SAFETY: This private client-data name is always populated with
        // QueryContext. SQLite owns it until this connection is destroyed.
        let context =
            match unsafe { db.get_clientdata::<QueryContext, _>(c"jwm_question_context")? } {
                Some(context) => context,
                None => {
                    let pointer = unsafe {
                        db.set_clientdata(
                            c"jwm_question_context",
                            Some(QueryContext {
                                active: RefCell::new(None),
                                registered: Cell::new(false),
                            }),
                        )?
                    };
                    unsafe { &*pointer }
                }
            };
        if !context.registered.get() {
            let pointer = ptr::from_ref(context).cast_mut().cast();
            register(db, c"jwm_question_stats", Some(fts_statistics), pointer)?;
            register(db, c"jwm_question_rank", Some(fts_rank), pointer)?;
            context.registered.set(true);
        }
        let mut active = context
            .active
            .try_borrow_mut()
            .map_err(|_| "Question query is already active")?;
        if active.is_some() {
            return Err("Question query is already active".into());
        }
        *active = Some(cancel.clone());
        drop(active);
        // SAFETY: The connection remains borrowed by this guard. The context
        // is connection-owned, and Drop clears this handler before releasing it.
        unsafe {
            ffi::sqlite3_progress_handler(
                db.handle(),
                1000,
                Some(query_progress),
                ptr::from_ref(context).cast_mut().cast(),
            );
        }
        Ok(Self { db, context })
    }
}

impl Drop for QueryGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: This guard owns the only progress hook on its private catalog
        // connection. No query is executing when its statement scope ends.
        unsafe {
            ffi::sqlite3_progress_handler(self.db.handle(), 0, None, ptr::null_mut());
        }
        self.context.active.borrow_mut().take();
    }
}

fn cancelled(context: &QueryContext) -> bool {
    context.active.try_borrow().map_or(true, |active| {
        active
            .as_ref()
            .is_some_and(|cancel| cancel.check().is_err())
    })
}

unsafe extern "C" fn query_progress(data: *mut c_void) -> c_int {
    // SAFETY: The progress hook receives our connection-owned QueryContext.
    c_int::from(unsafe { data.cast::<QueryContext>().as_ref() }.is_none_or(cancelled))
}

unsafe fn query_context<'a>(
    api: &ffi::Fts5ExtensionApi,
    fts: *mut ffi::Fts5Context,
) -> SqliteResult<&'a QueryContext> {
    let pointer = unsafe { api.xUserData.ok_or(ffi::SQLITE_ERROR)?(fts) };
    unsafe { pointer.cast::<QueryContext>().as_ref() }.ok_or(ffi::SQLITE_ERROR)
}

pub(super) fn statistics(
    db: &Connection,
    table: &str,
    expression: &str,
    phrases: usize,
    cancel: &Cancellation,
) -> Result<QuestionStatistics> {
    let _guard = QueryGuard::new(db, cancel)?;
    let matched = db
        .query_row(
            &format!(
                "SELECT jwm_question_stats({table}) FROM {table} WHERE {table} MATCH ? LIMIT 1"
            ),
            [expression],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    let (bytes, expected) = if let Some(bytes) = matched {
        (bytes, phrases)
    } else {
        // A catalog without matching terms still contributes its documents
        // and token lengths to the global BM25 denominator.
        let totals = db
            .query_row(
                &format!("SELECT jwm_question_stats({table}) FROM {table} LIMIT 1"),
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        (totals.unwrap_or_else(|| vec![0; 16]), 0)
    };
    if bytes.len() != 8 * (expected + 2) {
        return Err("Invalid question statistics response".into());
    }
    let (values, _) = bytes.as_chunks::<8>();
    let documents = i64::from_le_bytes(values[0]);
    let tokens = i64::from_le_bytes(values[1]);
    let mut frequencies: Vec<_> = values[2..]
        .iter()
        .map(|value| i64::from_le_bytes(*value))
        .collect();
    if documents < 0
        || tokens < 0
        || frequencies
            .iter()
            .any(|count| !(0..=documents).contains(count))
    {
        return Err("Invalid question statistics response".into());
    }
    frequencies.resize(phrases, 0);
    Ok(QuestionStatistics {
        documents,
        tokens,
        frequencies,
    })
}

pub(super) fn fts_api(db: &Connection) -> Result<*mut ffi::fts5_api> {
    let mut api: *mut ffi::fts5_api = ptr::null_mut();
    let output = ToSqlOutput::Pointer((ptr::addr_of_mut!(api).cast(), c"fts5_api_ptr", None));
    db.query_row("SELECT fts5(?)", [output], |_| Ok(()))?;
    if api.is_null() {
        return Err("SQLite FTS5 API unavailable".into());
    }
    Ok(api)
}

fn register(
    db: &Connection,
    name: &std::ffi::CStr,
    function: ffi::fts5_extension_function,
    user: *mut c_void,
) -> Result<()> {
    let api = fts_api(db)?;
    // SAFETY: SQLite supplies this table for the lifetime of `db`.
    let create =
        unsafe { (*api).xCreateFunction }.ok_or("SQLite FTS5 function registration unavailable")?;
    // SAFETY: The callbacks are static. Their context is owned by this
    // connection's client data until all statements have finished.
    let result = unsafe { create(api, name.as_ptr(), user, function, None) };
    if result != ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(result), None).into());
    }
    Ok(())
}

fn sqlite_ok(code: c_int) -> SqliteResult<()> {
    if code == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(code)
    }
}

struct PhraseCount<'a> {
    documents: i64,
    context: &'a QueryContext,
}

unsafe extern "C" fn count_document(
    _: *const ffi::Fts5ExtensionApi,
    _: *mut ffi::Fts5Context,
    data: *mut c_void,
) -> c_int {
    // SAFETY: xQueryPhrase invokes this callback synchronously with our counter.
    let count = unsafe { &mut *data.cast::<PhraseCount<'_>>() };
    if cancelled(count.context) {
        return ffi::SQLITE_INTERRUPT;
    }
    if let Some(next) = count.documents.checked_add(1) {
        count.documents = next;
        ffi::SQLITE_OK
    } else {
        ffi::SQLITE_TOOBIG
    }
}

unsafe extern "C" fn fts_statistics(
    api: *const ffi::Fts5ExtensionApi,
    fts: *mut ffi::Fts5Context,
    result: *mut ffi::sqlite3_context,
    _: c_int,
    _: *mut *mut ffi::sqlite3_value,
) {
    let stats = (|| -> SqliteResult<Vec<u8>> {
        // SAFETY: SQLite keeps the API and query context valid during the callback.
        let api = unsafe { &*api };
        let context = unsafe { query_context(api, fts)? };
        if cancelled(context) {
            return Err(ffi::SQLITE_INTERRUPT);
        }
        let phrases = unsafe { api.xPhraseCount.ok_or(ffi::SQLITE_ERROR)?(fts) };
        if phrases < 0 || phrases as usize > MAX_PHRASES {
            return Err(ffi::SQLITE_RANGE);
        }
        let mut documents = 0i64;
        let mut tokens = 0i64;
        unsafe {
            sqlite_ok(api.xRowCount.ok_or(ffi::SQLITE_ERROR)?(fts, &mut documents))?;
            sqlite_ok(api.xColumnTotalSize.ok_or(ffi::SQLITE_ERROR)?(
                fts,
                -1,
                &mut tokens,
            ))?;
        }
        let mut bytes = Vec::with_capacity(8 * (phrases as usize + 2));
        bytes.extend_from_slice(&documents.to_le_bytes());
        bytes.extend_from_slice(&tokens.to_le_bytes());
        for phrase in 0..phrases {
            let mut count = PhraseCount {
                documents: 0,
                context,
            };
            let user = ptr::addr_of_mut!(count).cast();
            unsafe {
                sqlite_ok(api.xQueryPhrase.ok_or(ffi::SQLITE_ERROR)?(
                    fts,
                    phrase,
                    user,
                    Some(count_document),
                ))?;
            }
            bytes.extend_from_slice(&count.documents.to_le_bytes());
        }
        Ok(bytes)
    })();
    // SAFETY: SQLite owns `result`. SQLITE_TRANSIENT copies the response before return.
    unsafe {
        match stats {
            Ok(bytes) => ffi::sqlite3_result_blob(
                result,
                bytes.as_ptr().cast(),
                bytes.len() as c_int,
                ffi::SQLITE_TRANSIENT(),
            ),
            Err(code) => ffi::sqlite3_result_error_code(result, code),
        }
    }
}

unsafe extern "C" fn fts_rank(
    api: *const ffi::Fts5ExtensionApi,
    fts: *mut ffi::Fts5Context,
    result: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let rank = (|| -> SqliteResult<f64> {
        // SAFETY: SQLite retains the argument values and FTS5 context for this call.
        let api = unsafe { &*api };
        let context = unsafe { query_context(api, fts)? };
        if cancelled(context) {
            return Err(ffi::SQLITE_INTERRUPT);
        }
        let phrases = unsafe { api.xPhraseCount.ok_or(ffi::SQLITE_ERROR)?(fts) };
        if argc != 1 || argv.is_null() || !(1..=MAX_PHRASES as c_int).contains(&phrases) {
            return Err(ffi::SQLITE_RANGE);
        }
        let value = unsafe { *argv };
        if value.is_null() {
            return Err(ffi::SQLITE_MISMATCH);
        }
        let data = unsafe { ffi::sqlite3_value_blob(value) };
        let size = unsafe { ffi::sqlite3_value_bytes(value) };
        if data.is_null() || size != 8 * (phrases + 1) {
            return Err(ffi::SQLITE_MISMATCH);
        }
        let (weights, _) =
            unsafe { slice::from_raw_parts(data.cast::<u8>(), size as usize) }.as_chunks::<8>();
        let average = f64::from_le_bytes(weights[0]);
        if !average.is_finite() || average <= 0.0 {
            return Err(ffi::SQLITE_MISMATCH);
        }
        let mut tokens = 0;
        let mut instances = 0;
        let mut counts = [0.0; MAX_PHRASES];
        unsafe {
            sqlite_ok(api.xColumnSize.ok_or(ffi::SQLITE_ERROR)?(
                fts,
                -1,
                &mut tokens,
            ))?;
            sqlite_ok(api.xInstCount.ok_or(ffi::SQLITE_ERROR)?(
                fts,
                &mut instances,
            ))?;
            if tokens < 0 || instances < 0 {
                return Err(ffi::SQLITE_CORRUPT);
            }
            let instance_at = api.xInst.ok_or(ffi::SQLITE_ERROR)?;
            for index in 0..instances {
                if index % 256 == 0 && cancelled(context) {
                    return Err(ffi::SQLITE_INTERRUPT);
                }
                let (mut phrase, mut column, mut offset) = (0, 0, 0);
                sqlite_ok(instance_at(
                    fts,
                    index,
                    &mut phrase,
                    &mut column,
                    &mut offset,
                ))?;
                let count = counts[..phrases as usize]
                    .get_mut(phrase as usize)
                    .ok_or(ffi::SQLITE_RANGE)?;
                *count += 1.0;
            }
        }
        let norm = 1.2 * (1.0 - 0.75 + 0.75 * f64::from(tokens) / average);
        let mut score = 0.0;
        for (weight, count) in weights[1..].iter().zip(counts) {
            let idf = f64::from_le_bytes(*weight);
            if !idf.is_finite() || idf <= 0.0 {
                return Err(ffi::SQLITE_MISMATCH);
            }
            score += idf * ((count * 2.2) / (count + norm));
        }
        Ok(-score)
    })();
    unsafe {
        match rank {
            Ok(value) => ffi::sqlite3_result_double(result, value),
            Err(code) => ffi::sqlite3_result_error_code(result, code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{ErrorCode, functions::FunctionFlags};

    #[test]
    fn cancellation_interrupts_active_sql_and_fts_callbacks_then_resets() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE VIRTUAL TABLE items USING fts5(body); INSERT INTO items VALUES ('journal recovery');").unwrap();
        let cancel = Cancellation::default();
        let abort = cancel.clone();
        db.create_scalar_function(
            "cancel_running_query",
            0,
            FunctionFlags::default(),
            move |_| {
                abort.cancel();
                Ok(0i64)
            },
        )
        .unwrap();
        {
            let guard = QueryGuard::new(&db, &cancel).unwrap();
            let error = db.query_row(
                "SELECT jwm_question_stats(items) FROM items WHERE items MATCH 'journal' AND cancel_running_query()=0 LIMIT 1",
                [], |row| row.get::<_, Vec<u8>>(0),
            ).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(ErrorCode::OperationInterrupted)
            );
            let mut count = PhraseCount {
                documents: 0,
                context: guard.context,
            };
            let result = unsafe {
                count_document(
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::from_mut(&mut count).cast(),
                )
            };
            assert_eq!(result, ffi::SQLITE_INTERRUPT);
            assert_eq!(count.documents, 0);
        }
        // Re-registering the same connection uses one owned callback context,
        // with a fresh token and no dangling progress handler from the failure.
        let next = Cancellation::default();
        let abort = next.clone();
        db.create_scalar_function(
            "cancel_running_query",
            0,
            FunctionFlags::default(),
            move |_| {
                abort.cancel();
                Ok(0i64)
            },
        )
        .unwrap();
        {
            let _guard = QueryGuard::new(&db, &next).unwrap();
            let error = db.query_row(
                "WITH RECURSIVE counted(x) AS (SELECT cancel_running_query() UNION ALL SELECT x+1 FROM counted WHERE x<1000000) SELECT sum(x) FROM counted",
                [], |row| row.get::<_, i64>(0),
            ).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(ErrorCode::OperationInterrupted)
            );
        }
        let total: i64 = db.query_row(
            "WITH RECURSIVE counted(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM counted WHERE x<1000) SELECT sum(x) FROM counted",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(total, 500_500);
        let stats = statistics(&db, "items", "journal", 1, &Cancellation::default()).unwrap();
        assert_eq!(stats.documents, 1);
        assert_eq!(stats.frequencies, [1]);
    }
}
