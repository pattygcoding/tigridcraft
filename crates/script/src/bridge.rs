//! The `"gridcraft"` host module registered into Tiger's [`Embedder`].
//!
//! Host closures need `'static` lifetimes while [`Session`] is borrowed mutably
//! for each invocation. [`SessionGuard`] temporarily moves the caller's
//! [`Session`] into an `Rc<RefCell<Option<Session>>>` (possible without `unsafe`
//! because [`Session`] implements [`Default`]) and restores it on `Drop`, even
//! if a panic unwinds.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

use gridcraft_engine::Session;
use gridcraft_engine::cmd::tiger::TigerEvent;
use serde_json::{Map, Value as Json, json};
use tiger_evaluator::{Embedder, Keyword, Value as TigerValue, host_function};

use crate::convert::{json_to_tiger, tiger_to_json};

thread_local! {
    static CURRENT_EVENT: RefCell<Option<TigerEvent>> = const { RefCell::new(None) };
}

/// Temporarily exposes the active [`TigerEvent`] to `gridcraft.event()` and restores the prior
/// value on drop (including across panics).
pub(crate) struct EventContextGuard {
    previous: Option<TigerEvent>,
}

impl EventContextGuard {
    pub(crate) fn enter(event: TigerEvent) -> Self {
        let previous = CURRENT_EVENT.with(|slot| slot.borrow_mut().replace(event));
        Self { previous }
    }
}

impl Drop for EventContextGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        CURRENT_EVENT.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Maximum bytes captured from Tiger `print` output during a single invocation.
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Commands that must not run from inside a Tiger script because they manage
/// interactive undo groups on the active workbook.
const DENIED_COMMANDS: &[&str] = &["automate.stopAction", "macro.debug"];

pub(crate) type SessionSlot = Rc<RefCell<Option<Session>>>;

/// Temporarily moves a mutable [`Session`] into a shared [`SessionSlot`] and
/// moves it back when dropped.
pub(crate) struct SessionGuard<'a> {
    target: &'a mut Session,
    slot: SessionSlot,
}

impl<'a> SessionGuard<'a> {
    pub(crate) fn attach(session: &'a mut Session, slot: &SessionSlot) -> Self {
        let taken = std::mem::take(session);
        *slot.borrow_mut() = Some(taken);
        Self { target: session, slot: Rc::clone(slot) }
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.slot.borrow_mut().take() {
            *self.target = session;
        }
    }
}

/// Shared byte buffer passed to [`Embedder::new`] so captured `print` output
/// can be cleared before and drained after each script invocation.
#[derive(Clone, Default)]
pub(crate) struct OutputBuffer {
    bytes: Rc<RefCell<Vec<u8>>>,
}

impl OutputBuffer {
    pub(crate) fn clear(&self) {
        self.bytes.borrow_mut().clear();
    }

    pub(crate) fn take_string(&self) -> String {
        let raw = std::mem::take(&mut *self.bytes.borrow_mut());
        String::from_utf8_lossy(&raw).into_owned()
    }

    pub(crate) fn writer(&self) -> Box<dyn Write> {
        Box::new(SharedWriter { bytes: Rc::clone(&self.bytes) })
    }
}

struct SharedWriter {
    bytes: Rc<RefCell<Vec<u8>>>,
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut out = self.bytes.borrow_mut();
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(out.len());
        if buf.len() > remaining {
            return Err(io::Error::other(format!("script output exceeded the {MAX_OUTPUT_BYTES}-byte limit")));
        }
        out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Registers the native `"gridcraft"` module on `embedder`.
pub(crate) fn register_gridcraft_module(embedder: &mut Embedder, slot: &SessionSlot) -> Result<(), String> {
    let run_slot = Rc::clone(slot);
    let get_cell_slot = Rc::clone(slot);
    let get_range_slot = Rc::clone(slot);
    let active_sheet_slot = Rc::clone(slot);
    let sheet_names_slot = Rc::clone(slot);

    let members = vec![
        ("run".to_string(), host_function("run", move |args, kw| host_run(&run_slot, args, kw))),
        ("get_cell".to_string(), host_function("get_cell", move |args, kw| host_get_cell(&get_cell_slot, args, kw))),
        ("get_range".to_string(), host_function("get_range", move |args, kw| host_get_range(&get_range_slot, args, kw))),
        ("active_sheet".to_string(), host_function("active_sheet", move |args, kw| host_active_sheet(&active_sheet_slot, args, kw))),
        ("sheet_names".to_string(), host_function("sheet_names", move |args, kw| host_sheet_names(&sheet_names_slot, args, kw))),
        ("event".to_string(), host_function("event", host_event)),
    ];
    embedder.define_module("gridcraft", members)
}

fn host_event(args: &[TigerValue], keywords: &[Keyword]) -> Result<TigerValue, String> {
    reject_keywords("event", keywords)?;
    if !args.is_empty() {
        return Err(format!("gridcraft.event: expected 0 arguments, got {}", args.len()));
    }
    let val = CURRENT_EVENT.with(|slot| match slot.borrow().as_ref() {
        None => TigerValue::Null,
        Some(TigerEvent::Open) => json_to_tiger(&json!({"type": "open"})),
        Some(TigerEvent::Edit { sheet, cell }) => json_to_tiger(&json!({"type": "edit", "sheet": sheet, "cell": cell.a1()})),
    });
    Ok(val)
}

fn with_session<R>(slot: &SessionSlot, f: impl FnOnce(&mut Session) -> Result<R, String>) -> Result<R, String> {
    let mut borrow = slot.try_borrow_mut().map_err(|_| "re-entrant access to the GridCraft session is not allowed".to_string())?;
    let session = borrow.as_mut().ok_or_else(|| "no GridCraft session is attached to this script runtime".to_string())?;
    f(session)
}

fn reject_keywords(fn_name: &str, keywords: &[Keyword]) -> Result<(), String> {
    if let Some(first) = keywords.first() {
        return Err(format!("gridcraft.{fn_name}: unexpected keyword argument `{}`", first.name));
    }
    Ok(())
}

fn parse_sheet_arg(fn_name: &str, arg: &TigerValue) -> Result<Option<Json>, String> {
    if arg.is_null() {
        return Ok(None);
    }
    if let Some(name) = arg.as_str() {
        return Ok(Some(Json::String(name.to_string())));
    }
    if let Some(index) = arg.as_i64()
        && index >= 0
    {
        return Ok(Some(json!(index)));
    }
    Err(format!("gridcraft.{fn_name}: sheet must be a sheet name string or non-negative index, got {}", arg.type_name()))
}

fn host_run(slot: &SessionSlot, args: &[TigerValue], keywords: &[Keyword]) -> Result<TigerValue, String> {
    reject_keywords("run", keywords)?;
    if args.is_empty() || args.len() > 2 {
        return Err(format!("gridcraft.run: expected 1 or 2 arguments (command_id, params?), got {}", args.len()));
    }
    let command_id = args[0].as_str().ok_or_else(|| format!("gridcraft.run: command_id must be a string, got {}", args[0].type_name()))?;
    if DENIED_COMMANDS.contains(&command_id) {
        return Err(format!("gridcraft.run: `{command_id}` cannot run inside a Tiger script"));
    }
    let params = match args.get(1) {
        None | Some(TigerValue::Null) => Json::Object(Map::new()),
        Some(value @ TigerValue::Dict(_)) => tiger_to_json(value)?,
        Some(other) => {
            return Err(format!("gridcraft.run: params for `{command_id}` must be a dictionary, got {}", other.type_name()));
        }
    };
    let result = with_session(slot, |session| session.execute_headless(command_id, params).map_err(|e| e.to_string()))?;
    Ok(json_to_tiger(&result))
}

fn host_get_cell(slot: &SessionSlot, args: &[TigerValue], keywords: &[Keyword]) -> Result<TigerValue, String> {
    reject_keywords("get_cell", keywords)?;
    if args.is_empty() || args.len() > 2 {
        return Err(format!("gridcraft.get_cell: expected 1 or 2 arguments (address, sheet?), got {}", args.len()));
    }
    let address = args[0].as_str().ok_or_else(|| format!("gridcraft.get_cell: address must be a string, got {}", args[0].type_name()))?;
    let mut params = Map::new();
    params.insert("cell".to_string(), Json::String(address.to_string()));
    if let Some(sheet_arg) = args.get(1)
        && let Some(sheet_json) = parse_sheet_arg("get_cell", sheet_arg)?
    {
        params.insert("sheet".to_string(), sheet_json);
    }
    let result = with_session(slot, |session| session.execute_headless("cell.get", Json::Object(params)).map_err(|e| e.to_string()))?;
    Ok(json_to_tiger(&result["value"]))
}

fn host_get_range(slot: &SessionSlot, args: &[TigerValue], keywords: &[Keyword]) -> Result<TigerValue, String> {
    reject_keywords("get_range", keywords)?;
    if args.len() > 2 {
        return Err(format!("gridcraft.get_range: expected 0 to 2 arguments (address?, sheet?), got {}", args.len()));
    }
    let mut params = Map::new();
    if let Some(addr_arg) = args.first()
        && !addr_arg.is_null()
    {
        let address = addr_arg.as_str().ok_or_else(|| format!("gridcraft.get_range: address must be a string, got {}", addr_arg.type_name()))?;
        params.insert("range".to_string(), Json::String(address.to_string()));
    }
    if let Some(sheet_arg) = args.get(1)
        && let Some(sheet_json) = parse_sheet_arg("get_range", sheet_arg)?
    {
        params.insert("sheet".to_string(), sheet_json);
    }
    let result = with_session(slot, |session| session.execute_headless("sheet.read", Json::Object(params)).map_err(|e| e.to_string()))?;
    Ok(json_to_tiger(&result["values"]))
}

fn host_active_sheet(slot: &SessionSlot, args: &[TigerValue], keywords: &[Keyword]) -> Result<TigerValue, String> {
    reject_keywords("active_sheet", keywords)?;
    if !args.is_empty() {
        return Err(format!("gridcraft.active_sheet: expected 0 arguments, got {}", args.len()));
    }
    let name = with_session(slot, |session| {
        let doc = session.doc().map_err(|e| e.to_string())?;
        let sheet = doc.wb.active().ok_or_else(|| "no active sheet".to_string())?;
        Ok(sheet.name.clone())
    })?;
    Ok(TigerValue::string(&name))
}

fn host_sheet_names(slot: &SessionSlot, args: &[TigerValue], keywords: &[Keyword]) -> Result<TigerValue, String> {
    reject_keywords("sheet_names", keywords)?;
    if !args.is_empty() {
        return Err(format!("gridcraft.sheet_names: expected 0 arguments, got {}", args.len()));
    }
    let names = with_session(slot, |session| {
        let doc = session.doc().map_err(|e| e.to_string())?;
        Ok(doc.wb.sheets.iter().map(|sh| TigerValue::string(&sh.name)).collect::<Vec<_>>())
    })?;
    Ok(TigerValue::list(names))
}
