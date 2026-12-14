//! Rules the original GridCraft gained after the fork (update of 14 December 2026), held to the
//! co-authoring rule that every browser computes the same workbook from the same entries.

use collab_core::ids::Seq;
use collab_live::client::{EntryView, LiveConfig, LiveEditor, Stamp};
use gridcraft_core::{CellError, CellRef, Value};
use gridcraft_engine::coauthor::{GRIDCRAFT_LIVE_FORMAT, GridCoauthor, GridLiveEditor, explicit_params};
use gridcraft_engine::fingerprint::{DocId, fingerprint};
use gridcraft_engine::{DocState, Session, Trust, io};
use gridcraft_model::Style;
use protocol::live::ParticipantNo;
use serde_json::{Value as Json, json};
use std::sync::Arc;

use crate::live::{ClientPlace, DeterministicServer, OrderedEntry, session_with_sheets};

const STAMP: Stamp = Stamp { at_ms: 1_795_219_200_000, seed: 41 };

fn coauthor(session: Session) -> GridCoauthor {
    GridCoauthor::new(
        LiveConfig { format: GRIDCRAFT_LIVE_FORMAT.to_string(), crashed_at: None },
        GridLiveEditor::new(session).expect("editor builds"),
    )
}

fn entry(payload: &str, stamp: Option<Stamp>) -> EntryView<'_> {
    EntryView { seq: None, participant: ParticipantNo(1), own: false, stamp, payload }
}

/// A `cell.set` into column A as the wire carries it.
fn stored_cell_set(action: u64, row: u32, input: &str, formula: bool) -> String {
    json!({
        "version":1, "action":action,
        "command":{
            "id":"cell.set", "sheet":[0,0], "cell":{"sheet":[0,0],"row":[0,row],"col":[0,0]},
            "input":input, "originYear":2026, "formula":formula, "references":[]
        }
    })
    .to_string()
}

fn at(session: &Session, cell: &str) -> Value {
    session.doc().expect("document exists").wb.sheet(0).expect("sheet exists").value(CellRef::parse(cell).expect("cell parses"))
}

fn formula(session: &Session, cell: &str) -> Option<String> {
    let cell = CellRef::parse(cell).expect("cell parses");
    session.doc().expect("document exists").wb.sheet(0)?.cell(cell)?.formula.as_ref().map(|formula| formula.text.clone())
}

fn style(session: &Session, cell: &str) -> Style {
    let wb = &session.doc().expect("document exists").wb;
    wb.styles.get(wb.sheet(0).expect("sheet exists").style_id(CellRef::parse(cell).expect("cell parses"))).clone()
}

/// Two people in one room, each on their own session.
struct Pair {
    server: DeterministicServer,
    alice: GridCoauthor,
    bob: GridCoauthor,
    place: ClientPlace,
    now: u64,
}

impl Pair {
    fn new(alice: Session, bob: Session) -> Self {
        let mut server = DeterministicServer::new();
        let (mut alice, mut bob) = (coauthor(alice), coauthor(bob));
        let place = server.join(&mut alice, 10);
        server.join(&mut bob, 20);
        Self { server, alice, bob, place, now: 30 }
    }

    fn on(setup: impl Fn(&mut Session)) -> Self {
        let build = || {
            let mut session = session_with_sheets(&["Sheet1"]);
            setup(&mut session);
            session
        };
        Self::new(build(), build())
    }

    fn deliver(&mut self, step: &collab_live::client::Step) -> OrderedEntry {
        let proposal = self.server.one_proposal(&self.place, step);
        let ordered = self.server.order(&proposal, STAMP.at_ms + self.now as i64, STAMP.seed);
        self.server.deliver_both(&mut self.alice, &mut self.bob, &ordered, self.now);
        self.now += 10;
        ordered
    }

    /// Alice runs a command, both receive it, and both must then hold the same workbook.
    fn run(&mut self, id: &str, params: Json) -> OrderedEntry {
        let step = self.alice.submit(id, params, 2026, self.now).expect("shared command submits");
        let ordered = self.deliver(&step);
        self.assert_same(id);
        ordered
    }

    fn undo(&mut self) {
        let step = self.alice.undo(self.now).expect("undo submits");
        self.deliver(&step);
        self.assert_same("undo");
    }

    fn assert_same(&self, when: &str) {
        let (a, b) = (fingerprint(self.alice.editor().session(), DocId(0)), fingerprint(self.bob.editor().session(), DocId(0)));
        assert_eq!(a.entered, b.entered, "entered content after {when}");
        assert_eq!(a.computed, b.computed, "computed content after {when}");
    }
}

/// The original now reads a typed `+5+4` as a formula. Entries stored before that say they hold
/// text, so a room or checkpoint history that has one must keep showing that text.
#[test]
fn a_stored_text_entry_that_starts_with_a_sign_stays_text() {
    let mut editor = GridLiveEditor::new(session_with_sheets(&["Sheet1"])).expect("editor builds");
    for (row, input) in ["+5+4", "-A9-1", "--"].iter().enumerate() {
        editor.apply(&entry(&stored_cell_set(row as u64 + 1, row as u32, input, false), Some(STAMP))).expect("stored entry applies");
        let cell = format!("A{}", row + 1);
        assert_eq!(at(editor.session(), &cell), Value::text(*input));
        assert_eq!(formula(editor.session(), &cell), None);
    }
}

#[test]
fn a_typed_sign_formula_is_shared_as_a_formula_and_its_undo_agrees() {
    let mut pair = Pair::on(|_| {});
    pair.run("cell.set", json!({"sheet":"Sheet1","cell":"A1","input":"--"}));
    pair.run("cell.set", json!({"sheet":"Sheet1","cell":"A2","input":"+5+4"}));
    assert_eq!(at(pair.bob.editor().session(), "A1"), Value::text("--"));
    assert_eq!(at(pair.bob.editor().session(), "A2"), Value::Number(9.0));
    assert!(formula(pair.bob.editor().session(), "A2").is_some());
    pair.run("cell.set", json!({"sheet":"Sheet1","cell":"A1","input":"later"}));
    pair.undo();
    assert_eq!(at(pair.bob.editor().session(), "A1"), Value::text("--"), "undo brings the text back as text");
}

/// Typing next to a table grows it in ordinary editing. A shared entry names its cells, and so
/// does its undo, so the table stays as it is for everybody.
#[test]
fn a_shared_entry_beside_a_table_does_not_grow_it() {
    let setup = |session: &mut Session| {
        session.execute("range.setValues", json!({"sheet":"Sheet1","range":"A1:B2","values":[["Name","Qty"],["a",1]]})).expect("data is entered");
        session.execute("insert.table", json!({"sheet":"Sheet1","range":"A1:B2","header":true})).expect("table is made");
    };
    let mut ordinary = session_with_sheets(&["Sheet1"]);
    setup(&mut ordinary);
    let range = |session: &Session| session.doc().expect("document exists").wb.sheet(0).expect("sheet exists").tables.first().expect("table").range;
    let before = range(&ordinary);
    ordinary.execute("cell.set", json!({"sheet":"Sheet1","cell":"A3","input":"b"})).expect("cell is set");
    assert_ne!(range(&ordinary), before, "ordinary editing grows the table");

    let mut pair = Pair::on(setup);
    pair.run("cell.set", json!({"sheet":"Sheet1","cell":"A3","input":"b"}));
    assert_eq!(range(pair.alice.editor().session()), before);
    assert_eq!(range(pair.bob.editor().session()), before);
}

/// Widening a column for a formatted number measures text with the machine's own fonts.
#[test]
fn column_widths_do_not_follow_one_machines_fonts() {
    let build = |scale: f32| {
        let mut session = session_with_sheets(&["Sheet1"]);
        session.execute("cell.set", json!({"sheet":"Sheet1","cell":"A1","input":"1234567.5"})).expect("number is set");
        session.text_width = Some(Arc::new(move |text, _, _| text.len() as f32 * scale));
        session
    };
    let mut pair = Pair::new(build(5.0), build(60.0));
    pair.run("home.numberFormat", json!({"sheet":"Sheet1","range":"A1","format":"Currency"}));
    pair.run("home.fontSize", json!({"sheet":"Sheet1","range":"A1","size":30}));
}

/// Format Cells sends whole styles, with the fields the original added.
#[test]
fn format_cells_with_new_style_fields_is_shared_and_undone() {
    let mut pair = Pair::on(|session| {
        session.execute("cell.set", json!({"sheet":"Sheet1","cell":"A1","input":"x"})).expect("text is set");
    });
    let before = style(pair.bob.editor().session(), "A1");
    let mut wanted = before.clone();
    wanted.font.outline = true;
    wanted.align.padding = [Some(3), None, Some(5), None];
    let wanted = serde_json::to_value(&wanted).expect("style serializes");
    pair.run("home.formatCells", json!({"sheet":"Sheet1","range":"A1","style":wanted}));
    let shared = style(pair.bob.editor().session(), "A1");
    assert!(shared.font.outline);
    assert_eq!(shared.align.padding, [Some(3), None, Some(5), None]);
    pair.undo();
    assert_eq!(style(pair.bob.editor().session(), "A1"), before);
}

/// The original refuses to delete a table's header row. The person who asks is told so, and an
/// entry a room accepted before the rule existed still deletes the row on every replay.
#[test]
fn a_table_header_row_is_kept_when_asked_but_a_stored_deletion_replays() {
    let delete = json!({"sheet":"Sheet1","rows":"1:1"});
    let mut plain = Pair::on(|_| {});
    let ordered = plain.run("home.deleteRows", delete.clone());

    let table = |session: &mut Session| {
        session.execute("range.setValues", json!({"sheet":"Sheet1","range":"A1:B2","values":[["Name","Qty"],["a",1]]})).expect("data is entered");
        session.execute("insert.table", json!({"sheet":"Sheet1","range":"A1:B2","header":true})).expect("table is made");
    };
    let mut pair = Pair::on(table);
    assert!(explicit_params(pair.alice.editor().session(), "home.deleteRows", delete).is_err());
    let below = json!({"sheet":"Sheet1","rows":"2:2"});
    let below = explicit_params(pair.alice.editor().session(), "home.deleteRows", below).expect("a data row may go");
    pair.run("home.deleteRows", below);

    let mut session = session_with_sheets(&["Sheet1"]);
    table(&mut session);
    let mut editor = GridLiveEditor::new(session).expect("editor builds");
    editor.apply(&entry(&ordered.payload, Some(STAMP))).expect("stored entry applies");
    assert_eq!(at(editor.session(), "A1"), Value::text("a"), "the header row is gone");
}

/// A date typed without a year takes the entry's year, wherever the original now reads one.
#[test]
fn dates_without_a_year_take_the_entry_stamp() {
    let on_clock = |now: f64| {
        let mut session = session_with_sheets(&["Sheet1"]);
        session.doc_mut().expect("document exists").calc.fixed_now = Some(now);
        GridLiveEditor::new(session).expect("editor builds")
    };
    // Machines in 2001 and 2040; the entry is from 2026.
    let (mut old, mut new) = (on_clock(36_900.0), on_clock(51_200.0));
    for (row, input) in
        ["=0+\"3/4\"", "=EDATE(\"3/4\",1)", "=COUPNUM(\"3/4\",\"3/4/2050\",2)", "=YEARFRAC(\"3/4\",\"3/4/2050\",1)"].iter().enumerate()
    {
        let payload = stored_cell_set(row as u64 + 1, row as u32, input, true);
        assert!(old.apply(&entry(&payload, None)).expect("unstamped entry applies").read_stamp, "{input} must say it read the year");
        for editor in [&mut old, &mut new] {
            editor.apply(&entry(&payload, Some(STAMP))).expect("entry applies");
        }
        let cell = format!("A{}", row + 1);
        let value = at(old.session(), &cell);
        assert!(matches!(value, Value::Number(_)), "{input} gives {value:?}");
        assert_eq!(value, at(new.session(), &cell), "{input}");
    }
}

/// Which of two overlapping arrays keeps its cells now depends on which spilled first. A person
/// who joins from a checkpoint must see what the people already in the room see.
#[test]
fn overlapping_spills_survive_a_checkpoint() {
    let mut pair = Pair::on(|_| {});
    pair.run("cell.set", json!({"sheet":"Sheet1","cell":"A3","input":"=SEQUENCE(1,3)"}));
    pair.run("cell.set", json!({"sheet":"Sheet1","cell":"B1","input":"=SEQUENCE(4,1)"}));
    assert_eq!(at(pair.alice.editor().session(), "C3"), Value::Number(3.0), "the first array keeps its cells");
    assert_eq!(at(pair.alice.editor().session(), "B1"), Value::Error(CellError::Spill));

    let checkpoint = pair.alice.checkpoint(pair.server.head()).expect("checkpoint is written");
    let mut joined = coauthor(session_with_sheets(&["Old"]));
    joined.load_checkpoint(&checkpoint.bytes, &checkpoint.session_data, STAMP).expect("checkpoint loads");
    for cell in ["A3", "B3", "C3", "B1", "B2"] {
        assert_eq!(at(joined.editor().session(), cell), at(pair.alice.editor().session(), cell), "{cell}");
    }
}

/// Zoom and pane splits are each person's own and stay out of the shared file.
#[test]
fn personal_zoom_and_splits_stay_out_of_a_checkpoint() {
    let mut plain = Pair::on(|_| {});
    let mut viewed = Pair::on(|_| {});
    let view = viewed.alice.editor_mut().session_mut();
    view.execute("view.zoom", json!({"percent":150})).expect("zoom changes");
    view.execute("view.pageLayout", json!({})).expect("view changes");
    view.execute("view.zoom", json!({"percent":60})).expect("zoom changes");
    let bytes = |pair: &mut Pair| pair.alice.checkpoint(Seq(0)).expect("checkpoint is written").bytes;
    assert_eq!(bytes(&mut plain), bytes(&mut viewed));
}

/// Opening a file with a year-less date filter hides the rows the file hides; the year of the
/// machine that opens it decides nothing.
#[test]
fn opening_a_filtered_file_does_not_read_the_clock() {
    let mut session = session_with_sheets(&["Sheet1"]);
    session
        .execute("range.setValues", json!({"sheet":"Sheet1","range":"A1:A3","values":[["When"],["2020-03-04"],["2031-03-04"]]}))
        .expect("data is entered");
    session.execute("data.filter", json!({"sheet":"Sheet1","range":"A1:A3"})).expect("filter is added");
    session.execute("data.filterBy", json!({"column":"A","custom":{"op":">=","value":"3/4"}})).expect("filter is applied");
    let hidden = |session: &Session| {
        let wb = &session.doc().expect("document exists").wb;
        let sheet = wb.sheet(0).expect("sheet exists");
        assert!(sheet.autofilter.as_ref().is_some_and(|filter| !filter.criteria.is_empty()));
        [1, 2].map(|row| sheet.is_row_hidden(row))
    };
    let expected = hidden(&session);
    let saved = session.execute("file.saveBytes", json!({"format":"xlsx"})).expect("file saves");
    let bytes = io::base64_decode(saved["base64"].as_str().expect("bytes")).expect("base64 decodes");
    let (workbook, _) = io::open_bytes("Book1.xlsx", &bytes).expect("file opens");
    let mut opened = Session::new();
    opened.add_document(DocState::new(workbook, None, "Book1".into(), Trust::Local));
    assert_eq!(hidden(&opened), expected);
}
