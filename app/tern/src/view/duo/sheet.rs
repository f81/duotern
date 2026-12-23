//! What an agent asks on a sheet of its own ([`Sheet`]): omp's questions,
//! docked where its composer was, over its chat or a card in it, its plans,
//! and questionnaires.
//!
//! A sheet is read off the agent's surface ([`read`]), the page that shows
//! and no more. It is answered with the events a click on its controls
//! sends, so the program that drew it needs to know nothing of two screens.

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_term::{Document, Kind, Node, Screen};
use tern_surface::{props::Props, text};

use super::answer;
use crate::{
	agent_snapshot::{find_node, node_text, role},
	attention::Answer,
};

/// How far up a chat its newest blocks are looked through for an ask: it is
/// the last thing in one.
const RECENT: usize = 8;

/// A sheet, by the page of it that shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sheet {
	/// What it asks.
	pub title:  String,
	/// Which page shows (from 1), and of how many.
	pub step:   Option<(usize, usize)>,
	/// How long is left to answer it, as it says it.
	pub left:   String,
	/// It was put off: its agent can be talked to meanwhile, and all it takes
	/// is to be shown again ([`Self::go`]).
	pub parked: bool,
	/// What the page takes, top to bottom.
	pub fields: Vec<Field>,
	/// To the page before.
	pub back:   Option<Value>,
	/// On to the next page, or out with the answers.
	pub go:     Option<Press>,
	/// Leaves it unanswered.
	pub skip:   Option<Press>,
}

/// What tells a sheet's page from any other: what it asks, where it stands,
/// and what it takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
	title:  String,
	step:   Option<(usize, usize)>,
	/// What each field is called, and its choices.
	fields: Vec<(String, Vec<String>)>,
}

impl Page {
	/// Whether it asks what `other` does, whatever either takes by now.
	pub fn asks_as(&self, other: &Self) -> bool {
		self.title == other.title && self.step == other.step
	}
}

/// Something a page takes.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
	/// What it is called.
	pub label: String,
	/// What it takes.
	pub takes: Takes,
}

/// What a field takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Takes {
	/// One of these, or `many`.
	Choices {
		/// Any number of them.
		many:    bool,
		/// The one the sheet stands on.
		at:      usize,
		/// Each of them.
		choices: Vec<Choice>,
	},
	/// Words.
	Words {
		/// What they are so far.
		text: String,
		/// How they get there.
		puts: Puts,
	},
}

/// A choice of a field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
	/// Its name.
	pub label:  String,
	/// What it comes to.
	pub detail: String,
	/// It is picked.
	pub on:     bool,
	/// Picked, it takes words of one's own.
	pub other:  bool,
	/// What a click on it sends.
	click:      Value,
}

/// How words get into a field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Puts {
	/// Typed, once this event moved the keys there.
	Typed(Value),
	/// As this event's `value`.
	Sent(Value),
}

/// A button of the sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Press {
	/// What it says.
	pub label: String,
	/// What a click on it sends.
	pub click: Value,
}

/// What a spoken reply does to a sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Heard {
	/// Picks these choices of this field.
	Picks(usize, Vec<usize>),
	/// Goes into this field.
	Writes(usize),
	/// Goes into this field's choice that takes one's own words.
	Other(usize, usize),
	/// Goes on.
	Goes,
	/// Leaves the sheet.
	Skips,
	/// Is no answer, but for the agent to hear.
	Tells,
}

/// The sheet the program of `screen` asks on. `waits`, it says it waits on
/// the user: only then is its chat read for a questionnaire, which stays
/// there answered.
pub fn read(screen: &Screen, waits: bool) -> Option<Sheet> {
	let surface = screen.surfaces().live()?;
	let (doc, sf) = (surface.doc(), surface.id());
	let named = |region: &str, name: &str| {
		find_node(doc, doc.get(region)?, &|node| role(node).starts_with(name))
	};
	let recent = |test: fn(&Node) -> bool, deep: bool| {
		let newest = doc.get("main")?.children().iter().rev().take(RECENT);
		newest.filter_map(|id| doc.get(id)).find_map(|block| {
			if deep {
				find_node(doc, block, &test)
			} else {
				Some(block).filter(|block| test(block))
			}
		})
	};
	if let Some(plan) = named("layer", "omp.overlay.planReview") {
		return plan_of(doc, sf, plan);
	}
	let ask = named("dock", "omp.editor.ask")
		.or_else(|| named("layer", "omp.overlay.ask"))
		.or_else(|| named("dock", "omp.overlay.ask"))
		.or_else(|| recent(|node| role(node) == "omp.ask.card", false));
	if let Some(ask) = ask {
		return Reader::new(doc, sf).read(ask);
	}
	if !waits {
		return None;
	}
	questionnaire(sf, recent(|node| node.kind() == Kind::Questions, true)?)
}

impl Field {
	/// Whether any number of its choices can be picked.
	pub const fn takes_many(&self) -> bool {
		matches!(self.takes, Takes::Choices { many: true, .. })
	}
}

impl Sheet {
	/// The page that shows, as it is told from any other: what is picked on it
	/// makes no other of it.
	pub fn page(&self) -> Page {
		let fields = self.fields.iter().map(|field| {
			let choices = match &field.takes {
				Takes::Choices { choices, .. } => {
					choices.iter().map(|choice| choice.label.clone()).collect()
				},
				Takes::Words { .. } => Vec::new(),
			};
			(field.label.clone(), choices)
		});
		Page { title: self.title.clone(), step: self.step, fields: fields.collect() }
	}

	/// What touching choice `choice` of field `field` sends: that click, and
	/// the one that goes on when the page asks nothing else.
	pub fn pick(&self, field: usize, choice: usize) -> Vec<Value> {
		let mut events = self.clicks(field, &[choice], false);
		let more = match self.fields.get(field).map(|field| &field.takes) {
			Some(Takes::Choices { many, choices, .. }) => *many || choices[choice].other,
			_ => true,
		};
		if !more {
			self.go_on(&mut events);
		}
		events
	}

	/// What saying `picks` of field `field` sends: the clicks that pick them,
	/// and the one that goes on when the page asks nothing else.
	pub fn picks(&self, field: usize, picks: &[usize]) -> Vec<Value> {
		let mut events = self.clicks(field, picks, true);
		self.go_on(&mut events);
		events
	}

	/// Clicks on `picks` of field `field`. A click lets go of one of many
	/// that was picked, so `said`, those are left as they are.
	fn clicks(&self, field: usize, picks: &[usize], said: bool) -> Vec<Value> {
		let Some(Takes::Choices { many, choices, .. }) = self.fields.get(field).map(|f| &f.takes)
		else {
			return Vec::new();
		};
		let mut events: Vec<Value> = Vec::new();
		for choice in picks.iter().filter_map(|&at| choices.get(at)) {
			if said && *many && choice.on {
				continue;
			}
			let all = events
				.last_mut()
				.and_then(|event| event.get_mut("value"))
				.and_then(Value::as_array_mut);
			// A questionnaire takes a question's answers in one list.
			match (all, choice.click["value"].as_array()) {
				(Some(all), Some(more)) => {
					for value in more {
						if !all.contains(value) {
							all.push(value.clone());
						}
					}
				},
				_ => events.push(choice.click.clone()),
			}
		}
		events
	}

	/// Adds the click that goes on to `events`, when the page asks one thing.
	pub fn go_on(&self, events: &mut Vec<Value>) {
		if let [_] = self.fields[..]
			&& let Some(go) = &self.go
		{
			let mut click = go.click.clone();
			// The last of a questionnaire takes every answer, the new ones too.
			if let Some(answers) = click.get_mut("value").and_then(Value::as_object_mut) {
				for event in &*events {
					if let (Some(item), Some(value)) = (event["item"].as_str(), event.get("value")) {
						answers.insert(item.to_owned(), value.clone());
					}
				}
			}
			events.push(click);
		}
	}

	/// What `said` does to it.
	pub fn hear(&self, said: &str) -> Heard {
		for (at, field) in self.fields.iter().enumerate() {
			let Takes::Choices { many, choices, .. } = &field.takes else {
				continue;
			};
			let names: Vec<String> = choices.iter().map(|choice| choice.label.clone()).collect();
			let mut picks = answer::picks(said, &names, *many);
			if picks.len() > 1 {
				picks.retain(|&pick| !choices[pick].other);
			}
			if !picks.is_empty() {
				return Heard::Picks(at, picks);
			}
		}
		if self.skip.is_some() && answer::says(said, "duo.hear.skip") {
			return Heard::Skips;
		}
		if self.go.is_some() && answer::says(said, "duo.hear.next") {
			return Heard::Goes;
		}
		if let Some(at) = self.words() {
			return Heard::Writes(at);
		}
		match answer::word(said) {
			Some(Answer::Deny) if self.skip.is_some() => return Heard::Skips,
			Some(Answer::Once | Answer::Session) => match &self.fields[..] {
				// Yes to a list is what the sheet stands on, unless that says no.
				[Field { takes: Takes::Choices { many: false, at, choices }, .. }] => {
					let names: Vec<String> = choices.iter().map(|choice| choice.label.clone()).collect();
					if answer::agrees(&names, *at) {
						return Heard::Picks(0, vec![*at]);
					}
				},
				_ if self.go.is_some() => return Heard::Goes,
				_ => {},
			},
			_ => {},
		}
		for (at, field) in self.fields.iter().enumerate() {
			if let Takes::Choices { choices, .. } = &field.takes
				&& let Some(other) = choices.iter().position(|choice| choice.other)
			{
				return Heard::Other(at, other);
			}
		}
		Heard::Tells
	}

	/// The field words go into: the first still empty, else the first.
	pub fn words(&self) -> Option<usize> {
		let empty = |field: &Field| match &field.takes {
			Takes::Words { text, .. } => Some(text.is_empty()),
			Takes::Choices { .. } => None,
		};
		let at = |test: fn(bool) -> bool| self.fields.iter().position(|f| empty(f).is_some_and(test));
		at(|empty| empty).or_else(|| at(|_| true))
	}

	/// What clears the sheet for words to its agent: a plan is refined, a
	/// question left.
	pub fn clear(&self) -> Option<Press> {
		let refine = self.fields.iter().find_map(|field| match &field.takes {
			Takes::Choices { choices, .. } => choices
				.iter()
				.find(|choice| choice.label.starts_with("Refine"))
				.map(|choice| Press { label: choice.label.clone(), click: choice.click.clone() }),
			Takes::Words { .. } => None,
		});
		refine.or_else(|| self.skip.clone())
	}

	/// What `said` does to it, in its own words; empty when the words are the
	/// answer.
	pub fn meaning(&self, said: &str) -> String {
		let label = |press: Option<&Press>| press.map_or_default(|press| press.label.clone());
		match self.hear(said) {
			Heard::Picks(field, picks) => {
				let Takes::Choices { choices, .. } = &self.fields[field].takes else {
					return String::new();
				};
				let names: Vec<&str> = picks.iter().map(|&at| choices[at].label.as_str()).collect();
				names.join(", ")
			},
			Heard::Goes => label(self.go.as_ref()),
			Heard::Skips => label(self.skip.as_ref()),
			Heard::Tells => label(self.clear().as_ref()),
			Heard::Writes(_) | Heard::Other(..) => String::new(),
		}
	}
}

// ------------------------------------------------------------ omp's

/// omp's plan `plan`: what to do with it, each a click away.
fn plan_of(doc: &Document, sf: &str, plan: &Node) -> Option<Sheet> {
	let list = find_node(doc, plan, &|node| role(node) == "omp.plan.options")?;
	let head = text::plain(&Props(plan.props()).text("head"));
	let field = Field { label: String::new(), takes: choices(doc, sf, list, "activate")? };
	Some(Sheet { title: head, fields: vec![field], ..Sheet::default() })
}

/// List `list` as choices, each picked with an `ev`; `None` for a list of
/// anything else.
fn choices(doc: &Document, sf: &str, list: &Node, ev: &str) -> Option<Takes> {
	let selected = Props(list.props()).str("selected");
	let mut choices = Vec::new();
	let (mut many, mut at) = (false, 0);
	for item in doc.children(list).filter(|item| item.kind() == Kind::Item) {
		let p = Props(item.props());
		if p.flag("hidden") || p.flag("disabled") {
			continue;
		}
		let label = match text::plain(&p.text("label")) {
			label if label.is_empty() => node_text(doc, item),
			label => label,
		};
		let own = role(item);
		many |= own.rsplit('.').next() == Some("check");
		if selected == Some(item.id()) {
			at = choices.len();
		}
		let detail = match p.get("detail") {
			Some(Value::Object(span)) => Props(span).str("t").unwrap_or_default().to_owned(),
			_ => text::plain(&p.text("detail")),
		};
		choices.push(Choice {
			label,
			detail: detail.trim().to_owned(),
			on: p.str("tone") == Some("accent") || p.str("icon") == Some("check"),
			other: own.starts_with("omp.ask.other") || name_of(item) == "other",
			click: json!({ "ev": ev, "sf": sf, "id": list.id(), "item": item.id() }),
		});
	}
	(!choices.is_empty()).then_some(Takes::Choices { many, at, choices })
}

/// The last part of `node`'s id, what its parent calls it.
fn name_of(node: &Node) -> &str {
	node.id().rsplit(['.', '/', ':']).next().unwrap_or_default()
}

/// Reads omp's asks, which have been drawn a few ways: the question over a
/// list and its buttons, a form in pages, and a card with a fold for every
/// question.
struct Reader<'d> {
	doc:   &'d Document,
	sf:    &'d str,
	sheet: Sheet,
	/// What the page is about, from what it opens with.
	head:  String,
	/// The name of the next field.
	label: String,
	/// The card's questions: what opens each, answered or not, and `None`
	/// for the open one.
	folds: Vec<Option<(Value, bool)>>,
}

impl<'d> Reader<'d> {
	fn new(doc: &'d Document, sf: &'d str) -> Self {
		Self {
			doc,
			sf,
			sheet: Sheet::default(),
			head: String::new(),
			label: String::new(),
			folds: Vec::new(),
		}
	}

	fn read(mut self, ask: &'d Node) -> Option<Sheet> {
		self.visit(ask);
		self.unfold();
		let mut sheet = self.sheet;
		sheet.parked = role(ask).ends_with(".hidden");
		// One question goes by its own name, else by what the page is about.
		sheet.title = match &mut sheet.fields[..] {
			[field] if !field.label.is_empty() => std::mem::take(&mut field.label),
			_ => self.head,
		};
		let empty = sheet.fields.is_empty() && sheet.go.is_none() && sheet.skip.is_none();
		(!empty).then_some(sheet)
	}

	fn visit(&mut self, node: &'d Node) {
		let p = Props(node.props());
		if p.flag("hidden") {
			return;
		}
		match role(node) {
			"omp.actions" => return self.buttons(node),
			"omp.ask.question" | "omp.ask.legend" | "omp.ask.notice" => {
				return self.heads(node_text(self.doc, node));
			},
			"omp.ask.label" | "omp.ask.note" => {
				let label = node_text(self.doc, node);
				label
					.trim_end_matches([' ', '*'])
					.clone_into(&mut self.label);
				return;
			},
			"omp.ask.open" => self.folds.push(None),
			"omp.ask.fold" => return self.fold(node),
			"omp.ask.bullets" | "omp.ask.answers" | "omp.ask.card.head" => return,
			_ => {},
		}
		match node.kind() {
			Kind::Tabs => return self.pages(node),
			Kind::Section => self.heads(text::plain(&p.text("head"))),
			Kind::List => {
				if let Some(takes) = choices(self.doc, self.sf, node, "select") {
					return self.field(takes);
				}
			},
			Kind::Editor | Kind::Input => {
				let focus = json!({ "ev": "focus", "sf": self.sf, "id": node.id() });
				let text = p.str("text").unwrap_or_default().to_owned();
				return self.field(Takes::Words { text, puts: Puts::Typed(focus) });
			},
			_ => {},
		}
		for child in self.doc.children(node) {
			self.visit(child);
		}
	}

	/// The page opens with `text`.
	fn heads(&mut self, text: String) {
		if self.head.is_empty() {
			self.head = text;
		}
	}

	fn field(&mut self, takes: Takes) {
		let label = std::mem::take(&mut self.label);
		self.sheet.fields.push(Field { label, takes });
	}

	/// What a click on `node` that does `act` sends.
	fn click(&self, node: &Node, act: &str) -> Value {
		json!({ "ev": "action", "sf": self.sf, "id": node.id(), "act": act })
	}

	/// The ask's pages, its answers to look over the last.
	fn pages(&mut self, tabs: &Node) {
		let p = Props(tabs.props());
		let ids: Vec<&str> = p
			.arr("items")
			.iter()
			.filter_map(|item| item.get("id")?.as_str())
			.collect();
		let review = |id: &str| matches!(id, "review" | "submit");
		let count = ids.iter().filter(|id| !review(id)).count();
		let Some(at) = p
			.str("active")
			.and_then(|on| ids.iter().position(|&id| id == on))
		else {
			return;
		};
		if count > 1 && !review(ids[at]) {
			self.sheet.step = Some((at + 1, count));
		}
		self.sheet.back = at.checked_sub(1).map(
			|before| json!({ "ev": "select", "sf": self.sf, "id": tabs.id(), "item": ids[before] }),
		);
	}

	/// A question of the card that is not the open one.
	fn fold(&mut self, node: &Node) {
		let act = Props(node.props())
			.obj("actions")
			.and_then(|actions| actions.str("click"));
		let mark = find_node(self.doc, node, &|part| role(part) == "omp.ask.fold.mark");
		let answered = mark.is_some_and(|mark| node_text(self.doc, mark) == "✓");
		if let Some(act) = act {
			let open = self.click(node, act);
			self.folds.push(Some((open, answered)));
		}
	}

	/// The card goes on to its next open question, and out with the last.
	fn unfold(&mut self) {
		let Some(at) = self.folds.iter().position(Option::is_none) else {
			return;
		};
		if self.folds.len() > 1 {
			self.sheet.step = Some((at + 1, self.folds.len()));
		}
		self.sheet.back = at
			.checked_sub(1)
			.and_then(|before| Some(self.folds[before].as_ref()?.0.clone()));
		let (before, after) = self.folds.split_at(at);
		let next = after
			.iter()
			.chain(before)
			.flatten()
			.find(|(_, answered)| !answered);
		if let Some((open, _)) = next {
			let label = tr!("duo.foot.next_question").into_owned();
			self.sheet.go = Some(Press { label, click: open.clone() });
		}
	}

	fn buttons(&mut self, row: &'d Node) {
		for button in self.doc.children(row) {
			let p = Props(button.props());
			if button.kind() == Kind::Meter {
				self.sheet.left = p.str("label").unwrap_or_default().to_owned();
			}
			if role(button) != "omp.btn" || p.flag("hidden") || p.flag("disabled") {
				continue;
			}
			let act = p.obj("actions").and_then(|actions| actions.str("click"));
			let press = Press {
				label: node_text(self.doc, button),
				click: self.click(button, act.unwrap_or("click")),
			};
			match act.unwrap_or_else(|| name_of(button)) {
				"submit" | "next" | "choose" | "confirm" | "save-note" | "show" => {
					if self.sheet.go.is_none() || p.str("tone") == Some("accent") {
						self.sheet.go = Some(press);
					}
				},
				"cancel" | "skip" | "decline" => self.sheet.skip = Some(press),
				_ => {},
			}
		}
	}
}

// ------------------------------------------------------------ questionnaires

/// The question a `questions` node is at.
fn questionnaire(sf: &str, node: &Node) -> Option<Sheet> {
	let p = Props(node.props());
	let items = p.arr("items");
	let step = p
		.count("step")
		.unwrap_or(0)
		.min(items.len().checked_sub(1)?);
	let item = Props(items[step].as_object()?);
	let id = item.str("id")?;
	let answers = p.obj("answers");
	let given = answers.and_then(|answers| answers.get(id));
	let change = |value: Value| json!({ "ev": "change", "sf": sf, "id": node.id(), "item": id, "value": value });
	let many = item.flag("multi");
	let list = given.and_then(Value::as_array).cloned().unwrap_or_default();
	let choices: Vec<Choice> = item
		.arr("choices")
		.iter()
		.filter_map(|choice| {
			let (value, label, detail) = match choice {
				Value::Object(choice) => {
					let choice = Props(choice);
					let value = choice.get("value")?;
					(value, choice.str("label").or(value.as_str())?, choice.str("detail"))
				},
				value => (value, value.as_str()?, None),
			};
			let on = if many {
				list.contains(value)
			} else {
				given == Some(value)
			};
			let picked = if many {
				let mut all = list.clone();
				if on {
					all.retain(|one| one != value);
				} else {
					all.push(value.clone());
				}
				Value::Array(all)
			} else {
				value.clone()
			};
			Some(Choice {
				label: label.to_owned(),
				detail: detail.unwrap_or_default().to_owned(),
				on,
				other: false,
				click: change(picked),
			})
		})
		.collect();
	let mut fields = Vec::new();
	let field = |takes| Field { label: String::new(), takes };
	let named = choices.iter().any(|choice| choice.on);
	if !choices.is_empty() {
		fields.push(field(Takes::Choices { many, at: 0, choices }));
	}
	if item
		.get("other")
		.is_some_and(|other| *other != json!(false))
	{
		// A text no choice stands for is one's own.
		let text = given.and_then(Value::as_str).filter(|_| !named);
		let text = text.unwrap_or_default().to_owned();
		fields.push(field(Takes::Words { text, puts: Puts::Sent(change(Value::Null)) }));
	}
	let act =
		|act: &str| json!({ "ev": "action", "sf": sf, "id": node.id(), "act": act, "item": id });
	let go = if step + 1 < items.len() {
		Press { label: tr!("duo.foot.next_question").into_owned(), click: act("next") }
	} else {
		let all = answers.map_or_default(|answers| answers.0.clone());
		let click =
			json!({ "ev": "action", "sf": sf, "id": node.id(), "act": "submit", "value": all });
		Press { label: tr!("duo.foot.submit").into_owned(), click }
	};
	let skip = || Press { label: tr!("duo.ask.skip").into_owned(), click: act("skip") };
	Some(Sheet {
		title: item.str("prompt").unwrap_or_default().to_owned(),
		step: (items.len() > 1).then_some((step + 1, items.len())),
		fields,
		back: (step > 0).then(|| act("back")),
		go: Some(go),
		skip: (!item.flag("required")).then(skip),
		..Sheet::default()
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A program whose surface holds `node` in `region`.
	fn asking(region: &str, node: &Value) -> Screen {
		let mut screen = Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let mut feed = |verb: char, body: &Value| {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		};
		feed('q', &json!({"q": "hello", "v": [1], "app": "omp"}));
		feed('o', &json!({"id": "s:1", "mode": "inline", "chat": true}));
		let root = json!({"id": region, "k": "col", "c": [node]});
		feed('f', &json!({"sf": "s:1", "s": 1, "ops": [["add", region, "s:1", null, root]]}));
		screen
	}

	fn option(id: &str, role: &str, label: &str, more: Value) -> Value {
		let mut p = json!({"role": role, "label": [{"t": label}]});
		p.as_object_mut()
			.unwrap()
			.extend(more.as_object().unwrap().clone());
		json!({"id": id, "k": "item", "p": p})
	}

	fn button(id: &str, act: &str, label: &str, more: Value) -> Value {
		let mut p = json!({"role": "omp.btn", "text": label, "actions": {"click": act}});
		p.as_object_mut()
			.unwrap()
			.extend(more.as_object().unwrap().clone());
		json!({"id": id, "k": "button", "p": p})
	}

	fn actions(buttons: &[Value]) -> Value {
		json!({"id": "a.actions", "k": "row", "p": {"role": "omp.actions"}, "c": buttons})
	}

	fn select(item: &str) -> Value {
		json!({"ev": "select", "sf": "s:1", "id": "a.q", "item": item})
	}

	fn click(id: &str, act: &str) -> Value {
		json!({"ev": "action", "sf": "s:1", "id": id, "act": act})
	}

	/// omp's docked question: `options` over Skip and Submit.
	fn docked(options: &[Value]) -> Sheet {
		crate::i18n::init();
		let node = json!({"id": "a", "k": "col", "p": {"role": "omp.editor.ask"}, "c": [
			{"id": "a.question", "k": "md", "p": {"role": "omp.ask.question", "text": "What about frames without credits?"}},
			{"id": "a.q", "k": "list", "p": {"role": "omp.ask.options", "selected": "a.q/1"}, "c": options},
			actions(&[
				button("a.hide", "hide", "Hide", json!({})),
				button("a.cancel", "cancel", "Skip", json!({})),
				button("a.submit", "submit", "Submit", json!({"tone": "accent"})),
			]),
		]});
		read(&asking("dock", &node), false).expect("a sheet")
	}

	fn radios() -> Sheet {
		let detail = json!({"detail": [{"t": "The sender retries."}]});
		docked(&[
			option("a.q/0", "omp.ask.option", "Drop them", detail),
			option("a.q/1", "omp.ask.option", "Park in a replay buffer", json!({})),
			option("a.q/other", "omp.ask.option", "Other…", json!({})),
		])
	}

	fn checks() -> Sheet {
		docked(&[
			option("a.q/0", "omp.ask.check", "Unit tests", json!({"tone": "accent", "icon": "check"})),
			option("a.q/1", "omp.ask.check", "Integration test", json!({})),
			option("a.q/2", "omp.ask.check", "Fuzz the decoder", json!({})),
			option("a.q/other", "omp.ask.check", "Other…", json!({})),
		])
	}

	#[test]
	fn a_docked_question_is_answered_with_one_touch() {
		let sheet = radios();
		assert_eq!(sheet.title, "What about frames without credits?");
		assert_eq!(sheet.skip.as_ref().map(|skip| skip.label.as_str()), Some("Skip"));
		let [Field { takes: Takes::Choices { many: false, at: 1, choices }, .. }] = &sheet.fields[..]
		else {
			panic!("one list, on its second choice: {:?}", sheet.fields);
		};
		assert_eq!(choices[0].detail, "The sender retries.");
		assert_eq!(sheet.pick(0, 0), [select("a.q/0"), click("a.submit", "submit")]);
		// One's own answer is still to be said.
		assert_eq!(sheet.pick(0, 2), [select("a.q/other")]);
	}

	#[test]
	fn a_question_put_off_only_takes_being_shown_again() {
		crate::i18n::init();
		let node = json!({"id": "a", "k": "col", "p": {"role": "omp.editor.ask.hidden"}, "c": [
			actions(&[button("a.cancel", "cancel", "Skip", json!({})), button("a.show", "show", "Show", json!({}))]),
		]});
		let sheet = read(&asking("dock", &node), true).unwrap();
		assert!(sheet.parked);
		assert_eq!(sheet.go.unwrap().click, click("a.show", "show"));
	}

	#[test]
	fn a_spoken_reply_picks_writes_leaves_or_is_for_the_agent() {
		let sheet = radios();
		assert_eq!(sheet.hear("the second one"), Heard::Picks(0, vec![1]));
		assert_eq!(sheet.hear("drop them"), Heard::Picks(0, vec![0]));
		assert_eq!(sheet.hear("sounds good"), Heard::Picks(0, vec![1]), "what the sheet stands on");
		assert_eq!(sheet.hear("skip"), Heard::Skips);
		assert_eq!(sheet.hear("block until a credit returns"), Heard::Other(0, 2));
		let mut closed = sheet;
		let Takes::Choices { choices, .. } = &mut closed.fields[0].takes else {
			unreachable!()
		};
		choices.pop();
		assert_eq!(closed.hear("block until a credit returns"), Heard::Tells);
		assert_eq!(closed.clear().unwrap().click, click("a.cancel", "cancel"));
	}

	#[test]
	fn a_yes_never_picks_the_no_the_sheet_stands_on() {
		let plain = |id: &str, label: &str| option(id, "omp.ask.option", label, json!({}));
		let sheet = docked(&[plain("a.q/0", "Yes, delete it"), plain("a.q/1", "No, keep it")]);
		assert_eq!(sheet.hear("yes"), Heard::Picks(0, vec![0]));
		assert_eq!(sheet.hear("no"), Heard::Picks(0, vec![1]));
		// Which yes is for the agent to ask.
		let sheet = docked(&[
			plain("a.q/0", "Yes, this one"),
			plain("a.q/1", "No, keep it"),
			plain("a.q/2", "Yes, every one"),
		]);
		assert_eq!(sheet.hear("yes"), Heard::Tells);
	}

	#[test]
	fn several_choices_are_listed_and_what_was_picked_stays() {
		let sheet = checks();
		assert_eq!(sheet.pick(0, 1), [select("a.q/1")], "more may follow a touch");
		assert_eq!(sheet.pick(0, 0), [select("a.q/0")], "touched again it is let go");
		assert_eq!(sheet.hear("one and three"), Heard::Picks(0, vec![0, 2]));
		assert_eq!(sheet.hear("two, three"), Heard::Picks(0, vec![1, 2]));
		assert_eq!(sheet.hear("all of them"), Heard::Picks(0, vec![0, 1, 2]));
		assert_eq!(sheet.hear("done"), Heard::Goes);
		let submit = || click("a.submit", "submit");
		assert_eq!(sheet.picks(0, &[0, 2]), [select("a.q/2"), submit()]);
		assert_eq!(sheet.picks(0, &[0]), [submit()], "said again it stays picked");
	}

	#[test]
	fn a_forms_page_takes_words_and_counts_its_pages() {
		crate::i18n::init();
		let tab = |id: &str| json!({"id": id, "label": [{"t": id}]});
		let node = json!({"id": "a", "k": "col", "p": {"role": "omp.editor.ask"}, "c": [
			{"id": "a.tabs", "k": "tabs", "p": {"role": "omp.ask.questions", "active": "t1",
				"items": [tab("t0"), tab("t1"), tab("t2"), tab("review")]}},
			{"id": "a.body", "k": "list", "p": {"role": "omp.ask.options"}, "c": [
				{"id": "a.form", "k": "col", "p": {"role": "omp.ask.form"}, "c": [
					{"id": "a.h", "k": "text", "p": {"role": "omp.ask.heading", "text": "What the code does"}},
					{"id": "a.b", "k": "col", "p": {"role": "omp.ask.bullets"}},
					{"id": "a.l", "k": "text", "p": {"role": "omp.ask.label",
						"spans": [{"t": "What should a parked frame keep?"}, {"t": " *", "s": "error"}]}},
					{"id": "a.input", "k": "editor", "p": {"text": "", "sendable": false}},
				]},
			]},
			actions(&[button("a.next", "next", "Next", json!({"tone": "accent"}))]),
		]});
		let sheet = read(&asking("dock", &node), false).unwrap();
		assert_eq!(sheet.title, "What should a parked frame keep?");
		assert_eq!(sheet.step, Some((2, 3)));
		assert_eq!(
			sheet.back,
			Some(json!({"ev": "select", "sf": "s:1", "id": "a.tabs", "item": "t0"}))
		);
		assert_eq!(sheet.hear("no"), Heard::Writes(0), "a no is an answer in words");
		assert_eq!(sheet.hear("next"), Heard::Goes);
		assert_eq!(sheet.go.unwrap().click, click("a.next", "next"));
	}

	#[test]
	fn a_card_goes_on_to_its_next_unanswered_question() {
		crate::i18n::init();
		let fold = |id: &str, act: &str, mark: &str| {
			json!({"id": id, "k": "col", "p": {"role": "omp.ask.fold", "actions": {"click": act}}, "c": [
				{"id": format!("{id}.m"), "k": "text", "p": {"role": "omp.ask.fold.mark", "text": mark}},
			]})
		};
		let node = json!({"id": "a", "k": "col", "p": {"role": "omp.ask.card"}, "c": [
			{"id": "a.body", "k": "col", "c": [
				fold("g0", "open:0", "✓"),
				{"id": "g1", "k": "col", "p": {"role": "omp.ask.open"}, "c": [
					{"id": "g1.l", "k": "text", "p": {"role": "omp.ask.legend", "text": "Which tests?"}},
					{"id": "a.q", "k": "list", "p": {"role": "omp.ask.options"}, "c": [
						option("a.q/0", "omp.ask.option", "Unit tests", json!({})),
					]},
				]},
				fold("g2", "open:2", "✓"),
				fold("g3", "open:3", "○"),
			]},
			actions(&[button("a.submit", "submit", "Submit", json!({"tone": "accent"}))]),
		]});
		let sheet = read(&asking("main", &node), false).unwrap();
		assert_eq!((sheet.title.as_str(), sheet.step), ("Which tests?", Some((2, 4))));
		assert_eq!(sheet.back, Some(click("g0", "open:0")));
		assert_eq!(sheet.pick(0, 0), [select("a.q/0"), click("g3", "open:3")]);
	}

	#[test]
	fn a_plan_is_taken_by_name_or_with_a_yes_and_refined_by_anything_else() {
		crate::i18n::init();
		let step = |id: &str, label: &str| option(id, "", label, json!({}));
		let node = json!({"id": "p", "k": "overlay", "p": {"role": "omp.overlay.planReview", "head": "Return credits on ack"}, "c": [
			{"id": "p.toc", "k": "list", "p": {"role": "omp.plan.toc"}, "c": [step("p.toc/0", "Context")]},
			{"id": "a.q", "k": "list", "p": {"role": "omp.plan.options", "selected": "a.q/0"}, "c": [
				step("a.q/0", "Approve and execute"),
				step("a.q/1", "Approve and compact context"),
				step("a.q/2", "Approve and keep context (~18k / 200k)"),
				step("a.q/3", "Refine plan"),
				step("a.q/4", "Save and quit"),
			]},
		]});
		let sheet = read(&asking("layer", &node), false).unwrap();
		let takes = |item: &str| json!({"ev": "activate", "sf": "s:1", "id": "a.q", "item": item});
		assert_eq!(sheet.title, "Return credits on ack");
		for yes in ["go ahead", "yes", "approve"] {
			assert_eq!(sheet.hear(yes), Heard::Picks(0, vec![0]), "{yes}");
		}
		assert_eq!(sheet.hear("keep context"), Heard::Picks(0, vec![2]));
		assert_eq!(sheet.pick(0, 0), [takes("a.q/0")]);
		assert_eq!(sheet.hear("cover the retransmit path too"), Heard::Tells);
		assert_eq!(sheet.meaning("cover the retransmit path too"), "Refine plan");
		assert_eq!(sheet.clear().unwrap().click, takes("a.q/3"));
	}

	#[test]
	fn a_questionnaire_sends_every_answer_with_the_last() {
		crate::i18n::init();
		let choice = |value: &str, label: &str| json!({"value": value, "label": label});
		let node = json!({"id": "q", "k": "questions", "p": {
			"items": [
				{"id": "db", "prompt": "Which database?", "choices": [choice("pg", "Postgres")]},
				{"id": "env", "prompt": "Where?", "multi": true, "other": {"placeholder": "Elsewhere"},
					"choices": [choice("dev", "Development"), choice("prod", "Production"), choice("ci", "CI")]},
			],
			"step": 1, "answers": {"db": "pg", "env": ["dev"]},
		}});
		let screen = asking("main", &node);
		assert_eq!(read(&screen, false), None, "an agent that waits on nothing asks nothing");
		let sheet = read(&screen, true).unwrap();
		assert_eq!((sheet.title.as_str(), sheet.step), ("Where?", Some((2, 2))));
		let change = |value: Value| json!({"ev": "change", "sf": "s:1", "id": "q", "item": "env", "value": value});
		assert_eq!(sheet.pick(0, 0), [change(json!([]))], "touched again it is let go");
		assert_eq!(sheet.hear("two and three"), Heard::Picks(0, vec![1, 2]));
		assert_eq!(sheet.hear("the staging box"), Heard::Writes(1));
		// Alone on its page the answer goes out with the others.
		let alone = Sheet { fields: sheet.fields[..1].to_vec(), ..sheet };
		let all = json!(["dev", "prod", "ci"]);
		assert_eq!(alone.picks(0, &[1, 2]), [
			change(all.clone()),
			json!({"ev": "action", "sf": "s:1", "id": "q", "act": "submit", "value": {"db": "pg", "env": all}}),
		]);
	}
}
