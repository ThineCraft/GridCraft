//! The browser side of live co-authoring. The messages, the seat and its queue live in
//! `gridcraft-live-seat`.
//!
//! Nothing here logs a name, a frame, a payload or typed text: log lines name kinds and positions.

/// The browser side: hears the parent's live messages, converts them, and posts the answers.
/// Nothing here decides anything; [`LiveCore`] and [`LiveSeat`] do.
#[cfg(target_arch = "wasm32")]
pub mod web {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Arc;

    use gridcraft_engine::Session;
    use gridcraft_engine::coauthor::CellId;
    use gridcraft_engine::core::CellRef;
    use gridcraft_ui_egui::SheetApp;
    use gridcraft_ui_egui::live::{LiveLink, OtherPlace};
    use serde_json::{Map, Value as Json};
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::{JsCast as _, JsValue};

    use gridcraft_live_seat::{
        CrashNotes, LiveCore, LiveEditorMsg, LiveMsgError, LivePageMsg, LiveSeat, MAX_FRAME_BYTES, MAX_PEOPLE, PageBinaries, Refused,
        accepts_message, check_base_sizes, is_live_type, parse_page_msg,
    };

    /// The longest message `type` read; anything longer is not a live message.
    const MAX_TYPE_CHARS: u32 = 64;

    /// The scalar fields a live message may carry, besides `type`.
    const FIELDS: &[&str] = &["document", "format", "canEdit", "frame", "revision", "at"];
    const PERSON_FIELDS: &[&str] = &["participant", "name", "initials", "colour", "connected"];

    /// The crash note in the frame's session storage. A storage failure is logged without content.
    pub struct SessionNotes;

    fn session_storage() -> Option<web_sys::Storage> {
        web_sys::window()?.session_storage().ok()?
    }

    impl CrashNotes for SessionNotes {
        fn read(&self, key: &str) -> Option<String> {
            session_storage()?.get_item(key).ok()?
        }

        fn write(&self, key: &str, value: &str) {
            if session_storage().is_none_or(|storage| storage.set_item(key, value).is_err()) {
                log::warn!("live: the crash note could not be stored");
            }
        }

        fn remove(&self, key: &str) {
            if session_storage().is_none_or(|storage| storage.remove_item(key).is_err()) {
                log::warn!("live: the crash note could not be cleared");
            }
        }
    }

    struct Shared {
        core: LiveCore,
        parent: web_sys::Window,
        origin: String,
        ctx: egui::Context,
    }

    /// The live seat beside the egui app, shared with the message handler.
    #[derive(Clone)]
    pub struct LiveHost {
        shared: Rc<Shared>,
    }

    impl LiveHost {
        /// Listens to a same-origin parent window; `None` without one. `active` is the live flag
        /// the host bridge reads at Save; it follows the seat as each message is handled.
        pub fn connect(ctx: egui::Context, active: Rc<Cell<bool>>) -> Option<Self> {
            let window = web_sys::window()?;
            let parent = window.parent().ok().flatten()?;
            if js_sys::Object::is(&parent, &window) {
                return None;
            }
            let origin = window.location().origin().ok()?;
            if parent.location().origin().ok()? != origin {
                return None;
            }
            let core = LiveCore::with_flag(Arc::new(SessionNotes), active);
            let shared = Rc::new(Shared { core, parent: parent.clone(), origin: origin.clone(), ctx });
            let host = Self { shared };
            let listener = host.clone();
            let on_message = Closure::<dyn Fn(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
                let from_parent = event.source().is_some_and(|source| js_sys::Object::is(&source, &parent));
                if accepts_message(&event.origin(), &origin, from_parent) {
                    listener.hear(&event.data());
                }
            });
            if window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref()).is_err() {
                return None;
            }
            on_message.forget();
            Some(host)
        }

        /// The seat, for the screen. Borrow it only within a frame.
        pub fn seat(&self) -> &RefCell<LiveSeat> {
            self.shared.core.seat()
        }

        /// Runs one call into the app (`raw_input_hook`, `logic` or `ui`) with the shared session
        /// lent to it and the app's live link set, and takes the session back after the call,
        /// as [`LiveCore::during`] does: eframe runs a hidden tab without `ui`, and the seat
        /// must keep the session between calls to apply frames.
        pub fn during<T>(&self, app: &mut SheetApp, call: impl FnOnce(&mut SheetApp) -> T) -> T {
            let now = now_ms();
            let mut shown = std::mem::replace(&mut app.session, Session::new());
            let (before, result) = self.shared.core.during(&mut shown, now, |session| {
                std::mem::swap(session, &mut app.session);
                app.live = self.shared.core.is_lent().then(|| Box::new(WebLink(self.clone())) as Box<dyn LiveLink>);
                let result = call(app);
                app.live = None;
                std::mem::swap(session, &mut app.session);
                result
            });
            app.session = shown;
            self.post_all(&before);
            result
        }

        /// Posts what the screen's own change produced.
        pub fn post_all(&self, out: &[LiveEditorMsg]) {
            for message in out {
                self.post(message);
            }
        }

        fn hear(&self, data: &JsValue) {
            let message = match read(data) {
                Ok(Some(message)) => message,
                Ok(None) => return,
                Err(error) => {
                    log::warn!("live: a page message was refused: {error}");
                    return;
                }
            };
            for out in self.shared.core.hear(message, now_ms()) {
                self.post(&out);
            }
            self.shared.ctx.request_repaint();
        }

        fn post(&self, message: &LiveEditorMsg) {
            if let Err(error) = post_to(&self.shared.parent, &self.shared.origin, message) {
                log::warn!("live: {} could not be posted ({error})", message.kind());
            }
        }
    }

    /// The screen's link to the seat. Each call moves the shown session into the coauthor and
    /// back, and posts what it produced.
    struct WebLink(LiveHost);

    impl WebLink {
        fn local(&self, session: &mut Session, call: impl FnOnce(&mut LiveSeat, u64) -> Result<Vec<LiveEditorMsg>, Refused>) -> Result<(), String> {
            let result = {
                let mut seat = self.0.seat().try_borrow_mut().map_err(|_| "the live session is busy".to_string())?;
                seat.with_session(session, |seat| call(seat, now_ms()))
            };
            match result {
                Ok(out) => {
                    self.0.post_all(&out);
                    Ok(())
                }
                Err(refused) => {
                    // Frames the client's flush took go out with the refusal.
                    self.0.post_all(&refused.out);
                    Err(refused.error.to_string())
                }
            }
        }
    }

    impl LiveLink for WebLink {
        fn may_edit(&self) -> bool {
            self.0.seat().try_borrow().is_ok_and(|seat| seat.may_edit())
        }

        fn offline(&self) -> bool {
            self.0.seat().try_borrow().is_ok_and(|seat| seat.offline())
        }

        fn submit(&self, session: &mut Session, id: &str, params: Json, origin_year: i32) -> Result<(), String> {
            self.local(session, |seat, now| seat.submit(id, params, origin_year, now))
        }

        fn undo(&self, session: &mut Session) -> Result<(), String> {
            self.local(session, LiveSeat::undo)
        }

        fn redo(&self, session: &mut Session) -> Result<(), String> {
            self.local(session, LiveSeat::redo)
        }

        fn set_editing(&self, editing: bool) {
            if let Ok(mut seat) = self.0.seat().try_borrow_mut() {
                seat.set_editing(editing);
            }
        }

        fn others(&self) -> Vec<OtherPlace> {
            self.0.seat().try_borrow().map(|seat| seat.others()).unwrap_or_default()
        }

        fn undo_labels(&self) -> Vec<String> {
            self.0.seat().try_borrow().map(|seat| seat.undo_labels()).unwrap_or_default()
        }

        fn history_waiting(&self) -> bool {
            self.0.seat().try_borrow().map_or(true, |seat| seat.history_waiting())
        }

        fn cell_identity(&self, sheet: usize, cell: CellRef) -> Option<CellId> {
            self.0.seat().try_borrow().ok()?.cell_identity(sheet, cell)
        }

        fn find_cell(&self, id: CellId) -> Option<(usize, CellRef)> {
            self.0.seat().try_borrow().ok()?.find_cell(id)
        }
    }

    /// The page's clock: monotonic, in milliseconds.
    pub fn now_ms() -> u64 {
        let now = web_sys::window().and_then(|window| window.performance()).map_or(0.0, |performance| performance.now());
        if now.is_finite() && now > 0.0 { now as u64 } else { 0 }
    }

    fn post_to(parent: &web_sys::Window, origin: &str, message: &LiveEditorMsg) -> Result<(), String> {
        let error = |e: JsValue| e.as_string().unwrap_or_else(|| "a browser error".to_string());
        let object = js_sys::JSON::parse(&message.fields().to_string()).map_err(error)?;
        js_sys::Reflect::set(&object, &"type".into(), &message.kind().into()).map_err(error)?;
        let transfer = js_sys::Array::new();
        for (name, bytes) in message.binaries() {
            let array = js_sys::Uint8Array::from(bytes);
            transfer.push(&array.buffer());
            js_sys::Reflect::set(&object, &name.into(), &array).map_err(error)?;
        }
        if transfer.length() == 0 {
            parent.post_message(&object, origin).map_err(error)
        } else {
            parent.post_message_with_transfer(&object, origin, &transfer).map_err(error)
        }
    }

    /// Reads a page message: its scalar fields into JSON (bounded before anything is copied), its
    /// file bytes apart. `Ok(None)` for anything that is not a live message.
    fn read(data: &JsValue) -> Result<Option<LivePageMsg>, LiveMsgError> {
        let Some(kind) = field(data, "type") else { return Ok(None) };
        let Some(kind) = kind.dyn_ref::<js_sys::JsString>().filter(|kind| kind.length() <= MAX_TYPE_CHARS).and_then(|kind| kind.as_string()) else {
            return Ok(None);
        };
        if !is_live_type(&kind) {
            return Ok(None);
        }
        let mut map = scalars(data, FIELDS)?;
        map.insert("type".into(), Json::String(kind.clone()));
        if let Some(stamp) = field(data, "stamp").filter(JsValue::is_object) {
            map.insert("stamp".into(), Json::Object(scalars(&stamp, &["atMs", "seed"])?));
        }
        if let Some(people) = field(data, "people") {
            map.insert("people".into(), people_json(&people)?);
        }
        let binaries = if kind == "gridcraft:live-base" { base_binaries(data)? } else { PageBinaries::default() };
        parse_page_msg(&Json::Object(map), binaries)
    }

    fn field(data: &JsValue, name: &str) -> Option<JsValue> {
        js_sys::Reflect::get(data, &name.into()).ok().filter(|value| !value.is_undefined())
    }

    fn scalars(data: &JsValue, names: &[&'static str]) -> Result<Map<String, Json>, LiveMsgError> {
        let mut map = Map::new();
        for name in names {
            if let Some(value) = field(data, name) {
                map.insert((*name).to_string(), scalar(&value, name)?);
            }
        }
        Ok(map)
    }

    /// One scalar: a string is measured before it is copied (UTF-16 units never exceed UTF-8
    /// bytes, so a longer one is over the frame limit); anything else that is not a number,
    /// boolean or null becomes null and fails the field's check.
    fn scalar(value: &JsValue, name: &'static str) -> Result<Json, LiveMsgError> {
        if let Some(text) = value.dyn_ref::<js_sys::JsString>() {
            if text.length() as usize > MAX_FRAME_BYTES {
                return Err(LiveMsgError::TooLarge(name));
            }
            return Ok(value.as_string().map_or(Json::Null, Json::String));
        }
        if let Some(number) = value.as_f64() {
            const SAFE: f64 = 9_007_199_254_740_991.0;
            if number.fract() == 0.0 && number.abs() <= SAFE {
                return Ok(Json::from(number as i64));
            }
            return Ok(serde_json::Number::from_f64(number).map_or(Json::Null, Json::Number));
        }
        Ok(value.as_bool().map_or(Json::Null, Json::Bool))
    }

    fn people_json(people: &JsValue) -> Result<Json, LiveMsgError> {
        let Some(list) = people.dyn_ref::<js_sys::Array>() else { return Ok(Json::Null) };
        if list.length() as usize > MAX_PEOPLE {
            return Err(LiveMsgError::TooLarge("people"));
        }
        list.iter().map(|person| scalars(&person, PERSON_FIELDS).map(Json::Object)).collect::<Result<Vec<_>, _>>().map(Json::Array)
    }

    fn base_binaries(data: &JsValue) -> Result<PageBinaries, LiveMsgError> {
        let bytes = field(data, "bytes").and_then(|value| bytes_view(&value));
        let session_data = field(data, "sessionData").and_then(|value| bytes_view(&value));
        let Some(bytes) = bytes else { return Err(LiveMsgError::Invalid("bytes")) };
        check_base_sizes(f64::from(bytes.length()), session_data.as_ref().map(|data| f64::from(data.length())))?;
        Ok(PageBinaries { bytes: Some(bytes.to_vec()), session_data: session_data.map(|data| data.to_vec()) })
    }

    /// A `Uint8Array`, or a view of an `ArrayBuffer`, without copying.
    fn bytes_view(value: &JsValue) -> Option<js_sys::Uint8Array> {
        if let Some(array) = value.dyn_ref::<js_sys::Uint8Array>() {
            return Some(array.clone());
        }
        value.dyn_ref::<js_sys::ArrayBuffer>().map(|buffer| js_sys::Uint8Array::new(buffer))
    }
}
