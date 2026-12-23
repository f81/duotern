//! The two screens in use: a controller, a recognizer and an agent that
//! listens to its surface, and what the agent is sent.

use parking_lot::Mutex;
use stencil_term::{Inbox, Screen, Terminal};
use stencil_ui::{InputEvent, Key, Modifiers};
use stencil_window::system::HasSystem as _;

use super::*;
use crate::{session::Session, settings::Settings};

/// Everything a program was sent, words pasted into it as a `paste` event.
#[derive(Clone, Default)]
struct Sent(Arc<Mutex<Vec<u8>>>);

impl stencil_term::Link for Sent {
	fn write(&mut self, bytes: &[u8]) {
		self.0.lock().extend_from_slice(bytes);
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
		let event = json!({"ev": "paste", "text": text});
		self.write(format!("\x1b_tsp;e;{event}\x1b\\").as_bytes());
	}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

/// An agent on two screens.
struct Hub {
	app:   Tern,
	inbox: Inbox,
	sent:  Sent,
	frame: u64,
}

impl Hub {
	/// With `main` in its chat, over a composer.
	fn new(main: &[Json]) -> Self {
		crate::i18n::init();
		Self::over(Session::new(Settings::default(), std::env::temp_dir(), true), main)
	}

	/// The same, working on another computer.
	fn remote(main: &[Json]) -> Self {
		crate::i18n::init();
		let mut session = Session::new(Settings::default(), std::env::temp_dir(), true);
		let host = session.stage_host("me@spark").unwrap();
		session.new_space_on(host, None);
		session.set_host_state(host, HostState::Connected);
		Self::over(session, main)
	}

	fn over(mut session: Session, main: &[Json]) -> Self {
		let pane = session.new_agent(std::env::temp_dir(), "agent".to_owned(), None);
		let mut screen = Screen::with_config(100, 30, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let hello = json!({"q": "hello", "v": [1], "app": "agent", "features": ["send"]});
		let open = json!({"id": "s:1", "mode": "inline", "chat": true});
		screen.feed(format!("\x1b_tsp;q;{hello}\x1b\\\x1b_tsp;o;{open}\x1b\\").as_bytes());
		let (inbox, sent) = (Inbox::new(), Sent::default());
		session.pane_mut(pane).unwrap().term = Some(Terminal::remote(screen, sent.clone(), &inbox));
		let mut app = Tern::new(session);
		app.ui.set_viewport(833.0, 468.0, 1.0);
		app.duo.forced = true;
		let mut hub = Self { app, inbox, sent, frame: 0 };
		hub.ops(json!([
			["add", "main", "s:1", null, {"id": "main", "k": "col", "c": main}],
			["add", "dock", "s:1", null, {"id": "dock", "k": "col", "c": [
				{"id": "k", "k": "col", "p": {"composerPart": "composer"}, "c": [
					{"id": "k.input", "k": "editor", "p": {"sendable": true}},
				]},
			]}],
		]));
		hub.app
			.system_event(&SystemEvent::SpeechAccess(SpeechAccess::Ready));
		hub.sent();
		hub
	}

	/// The agent draws `ops`.
	fn ops(&mut self, ops: Json) {
		self.frame += 1;
		let frame = json!({"sf": "s:1", "s": self.frame, "ops": ops});
		self.says(&format!("\x1b_tsp;f;{frame}\x1b\\"));
	}

	/// The agent writes `bytes`.
	fn says(&mut self, bytes: &str) {
		self.app.stage.reclaim_terms(&mut self.app.session);
		self.inbox.push(bytes.as_bytes());
		self.app.session.poll();
		self.app.render();
	}

	/// `ms` go by.
	fn wait(&mut self, ms: f64) {
		let now = self.app.ui.now + ms;
		self.app.ui.update(now);
		self.app.ui.run_callbacks();
		self.app.stage.reclaim_terms(&mut self.app.session);
		self.app.drain_deferred();
		self.app.render();
	}

	fn button(&mut self, button: GamepadButton, down: bool) {
		assert!(
			self
				.app
				.gamepad(GamepadEvent::Button { button, down, repeat: false })
		);
	}

	fn tap(&mut self, button: GamepadButton) {
		self.button(button, true);
		self.button(button, false);
	}

	fn speech(&mut self, event: SpeechEvent) {
		self.app.system_event(&SystemEvent::Speech(event));
	}

	/// `words` said while a trigger is held.
	fn say(&mut self, words: &str) {
		self.button(GamepadButton::R2, true);
		self.speech(SpeechEvent::Listening);
		self.wait(600.0);
		self.speech(SpeechEvent::Partial(words.to_owned()));
		self.button(GamepadButton::R2, false);
		self.speech(SpeechEvent::Settled(vec![words.to_owned()]));
		self.speech(SpeechEvent::Ended(None));
	}

	/// What the agent was sent since last asked, acknowledgments aside.
	fn sent(&mut self) -> Vec<Json> {
		self.app.stage.reclaim_terms(&mut self.app.session);
		let bytes = std::mem::take(&mut *self.sent.0.lock());
		let text = String::from_utf8_lossy(&bytes);
		let events = text.split("\x1b_tsp;e;").skip(1).map(|event| {
			let json = event.split("\x1b\\").next().unwrap();
			serde_json::from_str::<Json>(json).expect(json)
		});
		events
			.filter(|event| {
				matches!(event["ev"].as_str(), Some("send" | "action" | "select" | "focus" | "paste"))
			})
			.collect()
	}

	fn state(&self) -> Json {
		state(&self.app)
	}

	/// The link to its computer changes.
	fn link(&mut self, state: HostState) {
		let host = self.app.session.current_host();
		self.app.session.set_host_state(host, state);
		self.app.render();
	}
}

/// The link dropped, and the client tries again.
fn reconnecting() -> HostState {
	HostState::Reconnecting { attempt: 1, error: "no answer".to_owned() }
}

/// A shell command that waits to be allowed.
fn approval() -> Json {
	asks("t", "git push -f")
}

/// Shell command `target` waits to be allowed, as tool `id`.
fn asks(id: &str, target: &str) -> Json {
	json!({"id": id, "k": "tool", "p": {"name": "bash", "title": "Bash", "target": target,
		"status": "ask", "confirm": "scopes"}})
}

const BLOCKED: &str = "\x1b]7501;state=blocked:kind=permission:app=agent\x1b\\";

/// An agent that waits for [`approval`], for long enough to be answered.
fn blocked() -> Hub {
	let mut hub = Hub::new(&[approval()]);
	hub.says(BLOCKED);
	assert_eq!(hub.state()["asks"]["code"], "git push -f");
	hub.wait(needs::ARM_MS);
	hub
}

/// Its approval was given elsewhere, and it waits for another.
fn asks_on(hub: &mut Hub) {
	hub.says("\x1b]7501;state=working:app=agent\x1b\\");
	hub.ops(json!([["del", "t"], ["add", "u", "main", null, asks("u", "rm -rf build")]]));
	hub.says(BLOCKED);
	assert_eq!(hub.state()["asks"]["code"], "rm -rf build");
}

#[test]
fn what_a_held_trigger_heard_goes_out_a_moment_after_it_is_let_go() {
	let mut hub = Hub::new(&[]);
	assert!(hub.app.is_duo());
	hub.say("Run the tests");
	assert_eq!(hub.state()["said"]["stage"], "leaving");
	hub.wait(voice::LEAVE_MS - 100.0);
	assert_eq!(hub.sent(), [] as [Json; 0], "it can still be taken back");
	hub.wait(200.0);
	let sent = hub.sent();
	assert_eq!(
		(sent.len(), &sent[0]["ev"], &sent[0]["text"]),
		(1, &json!("send"), &json!("Run the tests"))
	);
	assert_eq!(hub.state()["said"]["stage"], "idle");
}

#[test]
fn b_takes_a_message_back_to_be_fixed_and_a_sends_it() {
	let mut hub = Hub::new(&[]);
	hub.say("Rename it to foo");
	hub.tap(GamepadButton::B);
	hub.wait(2.0 * voice::LEAVE_MS);
	assert_eq!(hub.sent(), [] as [Json; 0]);
	assert_eq!(hub.state()["said"]["stage"], "draft");
	// Its last word picked, what is said next stands in for it.
	hub.tap(GamepadButton::Left);
	hub.say("bar");
	assert_eq!(hub.state()["said"]["text"], "Rename it to bar");
	hub.tap(GamepadButton::A);
	hub.wait(2.0 * voice::LEAVE_MS);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["text"]), (1, &json!("Rename it to bar")));
}

#[test]
fn a_message_taken_back_goes_to_whoever_shows() {
	let mut hub = Hub::new(&[]);
	hub.say("Rename it to foo");
	hub.tap(GamepadButton::B);
	let agent = To::Agents(vec![sent_to(&hub)]);
	assert_eq!(hub.app.duo.to, agent);
	hub.tap(GamepadButton::Start);
	assert!(matches!(hub.app.duo.to, To::New(_)), "a new agent's task instead");
	act_on(&mut hub.app, Act::Go(Scene::Talk));
	assert_eq!(hub.app.duo.to, agent);
	hub.tap(GamepadButton::A);
	assert_eq!(hub.sent()[0]["text"], json!("Rename it to foo"));
}

#[test]
fn an_approval_is_given_with_a_button_or_a_word() {
	let act = |hub: &mut Hub| {
		let sent = hub.sent();
		assert_eq!(sent.len(), 1, "{sent:?}");
		(sent[0]["act"].clone(), sent[0]["value"].clone())
	};
	let mut hub = blocked();
	hub.tap(GamepadButton::A);
	assert_eq!(act(&mut hub), (json!("allow"), json!("once")));
	let mut hub = blocked();
	hub.tap(GamepadButton::X);
	assert_eq!(act(&mut hub), (json!("deny"), Json::Null));
	let mut hub = blocked();
	hub.say("Always allow");
	hub.wait(2.0 * voice::LEAVE_MS);
	assert_eq!(act(&mut hub), (json!("allow"), json!("session")));
	// More than a no is a no, and the rest for the agent to hear.
	let mut hub = blocked();
	hub.say("Push to a branch instead");
	hub.wait(2.0 * voice::LEAVE_MS);
	let sent = hub.sent();
	assert_eq!(sent[0]["act"], "deny");
	let told = &hub.app.session.pane(sent_to(&hub)).unwrap().agent.prompt;
	assert!(
		sent
			.iter()
			.any(|event| event["text"] == "Push to a branch instead")
			|| told.as_deref() == Some("Push to a branch instead"),
		"{sent:?} {told:?}"
	);
}

/// The agent shown.
fn sent_to(hub: &Hub) -> u64 {
	hub.app.duo.agent.unwrap()
}

#[test]
fn an_answer_goes_to_no_other_question_than_it_was_said_to() {
	let mut hub = blocked();
	hub.say("Yes");
	assert_eq!(hub.state()["said"]["means"], "Allow once");
	asks_on(&mut hub);
	assert_eq!(hub.state()["said"]["means"], "", "it answers nothing any more");
	hub.wait(2.0 * voice::LEAVE_MS);
	assert_eq!(hub.sent(), [] as [Json; 0]);
	let state = hub.state();
	assert_eq!(
		(&state["said"]["stage"], &state["said"]["text"]),
		(&json!("draft"), &json!("Yes")),
		"it waits, for the agent itself"
	);
	assert_eq!(hub.app.duo.to, To::Agents(vec![sent_to(&hub)]));
}

#[test]
fn an_answer_by_hand_takes_the_place_of_the_one_on_its_way() {
	let mut hub = blocked();
	hub.say("Yes");
	let key = crate::needs::Key::Waits(sent_to(&hub));
	act_on(&mut hub.app, Act::Reply(key, needs::Act::Answer(Answer::Deny)));
	hub.wait(2.0 * voice::LEAVE_MS);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["act"]), (1, &json!("deny")), "{sent:?}");
	assert_eq!(hub.state()["said"]["stage"], "idle");
}

#[test]
fn a_question_that_just_came_up_takes_no_answer_yet() {
	let mut hub = Hub::new(&[approval()]);
	hub.says(BLOCKED);
	hub.tap(GamepadButton::Down);
	hub.tap(GamepadButton::A);
	assert_eq!(hub.sent(), [] as [Json; 0]);
	hub.wait(needs::ARM_MS);
	// The next one starts over, its first answer under A.
	hub.tap(GamepadButton::Down);
	asks_on(&mut hub);
	hub.tap(GamepadButton::A);
	assert_eq!(hub.sent(), [] as [Json; 0]);
	hub.wait(needs::ARM_MS);
	hub.tap(GamepadButton::A);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["id"], &sent[0]["value"]), (1, &json!("u"), &json!("once")));
}

#[test]
fn a_question_found_under_a_draft_takes_no_answer_yet() {
	let mut hub = blocked();
	hub.say("Yes");
	asks_on(&mut hub);
	hub.wait(2.0 * voice::LEAVE_MS);
	assert_eq!(hub.state()["said"]["stage"], "draft", "its question is gone");
	hub.tap(GamepadButton::X);
	assert_eq!(hub.state()["said"]["stage"], "idle");
	hub.tap(GamepadButton::A);
	assert_eq!(hub.sent(), [] as [Json; 0], "a press too many answers nothing");
	hub.wait(needs::ARM_MS);
	hub.tap(GamepadButton::A);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["id"], &sent[0]["value"]), (1, &json!("u"), &json!("once")));
}

#[test]
fn y_never_sends_a_checklist_and_a_does_past_its_last_row() {
	let mut hub = Hub::new(&[]);
	let check = |id: &str, label: &str| json!({"id": id, "k": "item", "p": {"role": "omp.ask.check", "label": label}});
	hub.ops(json!([["add", "a", "dock", null, {"id": "a", "k": "col", "p": {"role": "omp.editor.ask"}, "c": [
		{"id": "a.question", "k": "md", "p": {"role": "omp.ask.question", "text": "Which tests?"}},
		{"id": "a.q", "k": "list", "p": {"role": "omp.ask.options"}, "c": [
			check("a.q/0", "Unit tests"), check("a.q/1", "Fuzz the decoder"),
		]},
		{"id": "a.actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
			{"id": "a.submit", "k": "button", "p": {"role": "omp.btn", "text": "Submit", "actions": {"click": "submit"}}},
		]},
	]}]]));
	hub.wait(needs::ARM_MS);
	hub.sent();
	hub.tap(GamepadButton::Y);
	assert_eq!(hub.sent(), [] as [Json; 0]);
	hub.tap(GamepadButton::Down);
	hub.tap(GamepadButton::A);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["item"]), (1, &json!("a.q/1")), "a row is picked");
	hub.tap(GamepadButton::Down);
	assert!(foot(&hub).contains(&("A", "Submit".to_owned())), "{:?}", foot(&hub));
	hub.tap(GamepadButton::Down);
	hub.tap(GamepadButton::A);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["act"]), (1, &json!("submit")));
}

#[test]
fn a_touch_that_leaves_the_question_up_loses_nothing_said_to_it() {
	// A page with a choice and room for words, which write the same answer.
	let mut hub = Hub::new(&[json!({"id": "q", "k": "questions", "p": {
		"items": [{"id": "db", "prompt": "Which database?", "other": {"placeholder": "Another"},
			"choices": [{"value": "pg", "label": "Postgres"}, {"value": "lite", "label": "SQLite"}]}],
		"step": 0, "answers": {},
	}})]);
	hub.says(BLOCKED);
	hub.wait(needs::ARM_MS);
	hub.button(GamepadButton::R2, true);
	hub.speech(SpeechEvent::Listening);
	hub.speech(SpeechEvent::Partial("The shared box".to_owned()));
	hub.wait(600.0);
	let feed = Rc::clone(&hub.app.duo.link.borrow().feed);
	let feed::Pad::Ask(ask) = &feed.pad else {
		panic!("no question: {}", hub.state());
	};
	let feed::Does::Tap(pick) = &ask.rows().next().expect("a choice").button.does else {
		panic!("a choice is tapped");
	};
	hub.sent();
	act_on(&mut hub.app, pick.clone());
	hub.speech(SpeechEvent::Ended(None));
	hub.wait(2.0 * voice::LEAVE_MS);
	let state = hub.state();
	assert_eq!(
		(&state["said"]["stage"], &state["said"]["text"]),
		(&json!("draft"), &json!("The shared box"))
	);
	assert_eq!(hub.sent(), [] as [Json; 0], "nothing said undoes the touch by itself");

	// A sign-in's code copied: the question still waits for its answer.
	let mut hub = blocked();
	hub.say("Yes");
	let key = crate::needs::Key::Waits(sent_to(&hub));
	act_on(&mut hub.app, Act::Reply(key, needs::Act::Copy("AB12-CD34".to_owned())));
	hub.wait(2.0 * voice::LEAVE_MS);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["act"]), (1, &json!("allow")), "{sent:?}");
}

#[test]
fn a_quick_reply_leaves_what_is_being_said_alone() {
	let mut hub = Hub::new(&[]);
	hub.button(GamepadButton::R2, true);
	hub.speech(SpeechEvent::Listening);
	hub.speech(SpeechEvent::Partial("Rename it".to_owned()));
	hub.wait(600.0);
	act_on(&mut hub.app, Act::Say("Run the tests".to_owned()));
	assert_eq!(hub.state()["said"]["text"], "Rename it");
	hub.button(GamepadButton::R2, false);
	hub.speech(SpeechEvent::Ended(None));
	// One on its way out is on its own by then.
	act_on(&mut hub.app, Act::Say("Run the tests".to_owned()));
	hub.wait(2.0 * voice::LEAVE_MS);
	let sent = hub.sent();
	let texts: Vec<&Json> = sent.iter().map(|event| &event["text"]).collect();
	assert_eq!(texts.first(), Some(&&json!("Rename it")), "{sent:?}");
}

#[test]
fn a_message_goes_out_as_the_app_leaves_the_screen() {
	let mut hub = Hub::new(&[]);
	hub.say("Commit and push");
	hub.app
		.system_event(&SystemEvent::AppPhase(AppPhase::Background));
	let sent = hub.sent();
	assert_eq!(
		(sent.len(), &sent[0]["text"]),
		(1, &json!("Commit and push")),
		"no frame comes there"
	);
}

#[test]
fn the_flow_for_a_computer_ends_talking() {
	let mut hub = Hub::new(&[]);
	hub.button(GamepadButton::L2, true);
	assert!(hub.app.system.listening());
	stage(&mut hub, "on me@example.com example.ts.net");
	assert!(!hub.app.system.listening());
	hub.button(GamepadButton::L2, false);
	tailnet::close(&mut hub.app);
	hub.app.render();
	hub.button(GamepadButton::L2, true);
	assert!(hub.app.system.listening(), "the trigger talks again");
}

#[test]
fn what_an_approval_would_do_is_said_as_its_button_says_it() {
	crate::i18n::init();
	let mut hub = Hub::new(&[]);
	let button = |id: &str, label: &str, tone: Option<&str>| {
		json!({"id": id, "k": "button", "p": {"role": "omp.btn", "text": label, "tone": tone,
			"actions": {"click": "act"}}})
	};
	hub.ops(json!([["add", "p", "dock", null, {"id": "p", "k": "col", "p": {"role": "omp.overlay.permission"}, "c": [
		{"id": "p.q", "k": "md", "p": {"role": "omp.ask.question", "md": "Run `ls`"}},
		{"id": "p.actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
			button("p.deny", "Deny", None), button("p.allow", "Go ahead", Some("accent")),
		]},
	]}]]));
	hub.says(BLOCKED);
	hub.wait(needs::ARM_MS);
	hub.say("Yes");
	assert_eq!(hub.state()["said"]["means"], "Go ahead", "{}", hub.state());
}

#[test]
fn an_answer_of_ones_own_goes_where_its_sheet_makes_room() {
	let mut hub = Hub::new(&[]);
	let item = |id: &str, label: &str| json!({"id": id, "k": "item", "p": {"role": "omp.ask.option", "label": label}});
	hub.ops(json!([["add", "a", "dock", null, {"id": "a", "k": "col", "p": {"role": "omp.editor.ask"}, "c": [
		{"id": "a.question", "k": "md", "p": {"role": "omp.ask.question", "text": "Which store?"}},
		{"id": "a.q", "k": "list", "p": {"role": "omp.ask.options"}, "c": [
			item("a.q/0", "SQLite"), item("a.q/other", "Other…"),
		]},
		{"id": "a.actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
			{"id": "a.submit", "k": "button", "p": {"role": "omp.btn", "text": "Submit", "actions": {"click": "submit"}}},
		]},
	]}]]));
	assert_eq!(hub.state()["asks"]["answers"], json!(["SQLite", "Other…"]));
	hub.sent();
	hub.say("Postgres on the shared box");
	hub.wait(voice::LEAVE_MS + 100.0);
	let sent = hub.sent();
	assert_eq!(
		(sent.len(), &sent[0]["ev"], &sent[0]["item"]),
		(1, &json!("select"), &json!("a.q/other"))
	);
	hub.ops(
		json!([["add", "a.own", "a", "a.actions", {"id": "a.own", "k": "editor", "p": {"text": ""}}]]),
	);
	let sent = hub.sent();
	let words: Vec<&Json> = sent.iter().filter(|event| event["ev"] == "paste").collect();
	assert_eq!((words.len(), &words[0]["text"]), (1, &json!("Postgres on the shared box")));
	// Answered, the sheet goes and the agent can be talked to again.
	hub.ops(json!([["del", "a"]]));
	assert_eq!(hub.state()["asks"], Json::Null);
	assert_eq!(hub.state()["note"], json!(Outcome::Answered.label()));
}

#[test]
fn an_answer_its_sheet_made_no_room_for_waits_as_a_draft() {
	let mut hub = Hub::new(&[]);
	let other =
		json!({"id": "a.q/other", "k": "item", "p": {"role": "omp.ask.option", "label": "Other…"}});
	hub.ops(
		json!([["add", "a", "dock", null, {"id": "a", "k": "col", "p": {"role": "omp.editor.ask"}, "c": [
			{"id": "a.q", "k": "list", "p": {"role": "omp.ask.options"}, "c": [other]},
		]}]]),
	);
	hub.say("Postgres");
	hub.wait(voice::LEAVE_MS + 100.0);
	hub.wait(OWN_MS + 100.0);
	let state = hub.state();
	assert_eq!(
		(&state["said"]["stage"], &state["said"]["text"]),
		(&json!("draft"), &json!("Postgres"))
	);
}

#[test]
fn with_no_agent_a_new_one_shows_and_the_first_takes_its_place() {
	crate::i18n::init();
	let session = Session::new(Settings::default(), std::env::temp_dir(), true);
	let mut app = Tern::new(session);
	app.duo.forced = true;
	app.render();
	assert_eq!(state(&app)["scene"], "new");
	app.stage.reclaim_terms(&mut app.session);
	app.session
		.new_agent(std::env::temp_dir(), "agent".to_owned(), None);
	app.render();
	assert_eq!(state(&app)["scene"], "talk");
	// Asked for, it stays.
	app.gamepad(GamepadEvent::Button { button: GamepadButton::Start, down: true, repeat: false });
	app.render();
	assert_eq!(state(&app)["scene"], "new");
}

#[test]
fn closed_the_window_is_its_own_again() {
	let mut hub = Hub::new(&[]);
	hub.button(GamepadButton::R2, true);
	assert!(hub.app.system.listening());
	hub.speech(SpeechEvent::Listening);
	hub.speech(SpeechEvent::Partial("Rename it".to_owned()));
	hub.app.duo.forced = false;
	hub.app.render();
	assert!(!hub.app.is_duo());
	assert!(!hub.app.system.listening(), "nobody hears a microphone left open");
	let event = GamepadEvent::Button { button: GamepadButton::A, down: true, repeat: false };
	assert!(!hub.app.gamepad(event), "the controller is the system's again");
	hub.app.duo.forced = true;
	hub.app.render();
	let state = hub.state();
	assert_eq!(
		(&state["said"]["stage"], &state["said"]["text"]),
		(&json!("draft"), &json!("Rename it")),
		"what was said waits"
	);
}

/// Stages step `line` of the Tailscale flow (`sign-in`, `on me@x.com net`…)
/// as a scenario does, nothing real happening.
fn stage(hub: &mut Hub, line: &str) {
	let tokens = stencil_window::grammar::tokenize(&format!("tailnet {line}")).unwrap();
	let script = tailnet::Script::from_tokens(&tokens)
		.expect("a tailnet line")
		.expect("it reads");
	script.run(&mut hub.app).expect("the flow takes it");
	hub.wait(16.0);
}

/// What the lower screen's foot offers, the letter of each button first.
fn foot(hub: &Hub) -> Vec<(&'static str, String)> {
	let feed = Rc::clone(&hub.app.duo.link.borrow().feed);
	feed
		.foot
		.iter()
		.map(|button| (button.letter, button.label.clone()))
		.collect()
}

/// Types `text` into the field the upper screen shows.
fn type_above(hub: &mut Hub, text: &str) {
	let top = hub.app.duo.top;
	let field = hub.app.ui.query_all_in(top, ".du-tn-in").unwrap()[0];
	hub.app.ui.set_input_value(field, text);
}

/// Stages a tailnet with computers, two of them on, one off.
fn machines(hub: &mut Hub) {
	stage(hub, "on me@example.com example.ts.net");
	stage(hub, "machine alpha linux 192.0.2.2");
	stage(hub, "machine beta macOS 192.0.2.3");
	stage(hub, "machine zed windows 192.0.2.4 offline");
}

#[test]
fn the_pad_follows_the_flows_steps_and_their_buttons_wear_letters() {
	let mut hub = Hub::new(&[]);
	let step = |hub: &Hub| hub.state()["tailnet"]["kind"].clone();
	assert_eq!(hub.state()["tailnet"], Json::Null);
	stage(&mut hub, "sign-in https://login.tailscale.com/a/1a2b3c");
	assert_eq!(step(&hub), "sign-in");
	let letters: Vec<_> = foot(&hub).into_iter().map(|(letter, _)| letter).collect();
	assert_eq!(letters, ["B", "A"], "the lead stands last and is A");
	machines(&mut hub);
	assert_eq!(step(&hub), "machines");
	assert_eq!(hub.state()["tailnet"]["rows"], json!(["alpha", "beta", "zed"]));
	let letters: Vec<_> = foot(&hub).into_iter().map(|(letter, _)| letter).collect();
	assert_eq!(letters, ["B", "X"], "with rows showing, A picks one and the foot has no lead");
	stage(&mut hub, "join alpha");
	stage(&mut hub, "failed Nothing answered.");
	assert_eq!(step(&hub), "failed");
	let letters: Vec<_> = foot(&hub).into_iter().map(|(letter, _)| letter).collect();
	assert_eq!(letters, ["B", "X", "A"]);
	stage(&mut hub, "off");
	assert_eq!(hub.state()["tailnet"], Json::Null);
}

#[test]
fn a_and_the_directional_pad_pick_a_computer() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	assert_eq!(hub.state()["tailnet"]["at"], 0);
	hub.tap(GamepadButton::Down);
	assert_eq!(hub.state()["tailnet"]["at"], 1);
	hub.tap(GamepadButton::Down);
	hub.tap(GamepadButton::Down);
	assert_eq!(hub.state()["tailnet"]["at"], 2, "it stops at the last row");
	hub.tap(GamepadButton::Up);
	hub.tap(GamepadButton::A);
	hub.wait(16.0);
	let state = hub.state();
	assert_eq!(state["tailnet"]["kind"], "joining", "{state}");
	assert_eq!(state["tailnet"]["title"], "beta", "the row the cursor stood on");
	assert_eq!(state["tailnet"]["busy"], true);
}

#[test]
fn b_goes_back_and_the_triggers_talk_to_nobody() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	stage(&mut hub, "join alpha");
	assert_eq!(hub.state()["tailnet"]["kind"], "joining");
	hub.tap(GamepadButton::B);
	hub.wait(16.0);
	assert_eq!(hub.state()["tailnet"]["kind"], "machines");
	hub.button(GamepadButton::R2, true);
	assert!(!hub.app.system.listening(), "the flow has the pad");
	hub.button(GamepadButton::R2, false);
}

#[test]
fn a_password_typed_above_is_what_a_sends() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	stage(&mut hub, "join alpha");
	stage(&mut hub, "ask password me");
	let state = hub.state();
	assert_eq!(state["tailnet"]["kind"], "password");
	assert!(state["tailnet"]["field"].is_string(), "{state}");
	let top = hub.app.duo.top;
	let field = hub.app.ui.query_all_in(top, ".du-tn-in").unwrap()[0];
	assert_eq!(hub.app.ui.focused(), Some(field), "the system's keyboard comes up");
	hub.tap(GamepadButton::A);
	assert_eq!(hub.state()["tailnet"]["kind"], "password", "nothing typed, nothing sent");
	type_above(&mut hub, "hunter2");
	assert_eq!(upper::typed(&hub.app).as_deref(), Some("hunter2"));
	assert!(foot(&hub).contains(&("A", "Log in".to_owned())));
	hub.tap(GamepadButton::A);
	hub.wait(16.0);
	let state = hub.state();
	assert_eq!(
		(&state["tailnet"]["kind"], &state["tailnet"]["busy"]),
		(&json!("joining"), &json!(true))
	);
	assert_eq!(state["tailnet"]["field"], Json::Null, "the field is gone with its step");
}

#[test]
fn return_sends_what_is_typed_above() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	stage(&mut hub, "join alpha");
	stage(&mut hub, "ask password me");
	type_above(&mut hub, "hunter2");
	hub.app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	hub.wait(16.0);
	let state = hub.state();
	assert_eq!(
		(&state["tailnet"]["kind"], &state["tailnet"]["busy"]),
		(&json!("joining"), &json!(true))
	);
}

#[test]
fn link_leaves_the_flow_for_the_pasted_link() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	assert!(tailnet::is_open(&hub.app));
	hub.tap(GamepadButton::X);
	assert!(!tailnet::is_open(&hub.app));
	assert!(hub.app.duo.pastes, "the clipboard is read for the link");
}

#[test]
fn a_computer_that_does_not_come_back_can_be_tried_again_or_left() {
	let mut hub = Hub::new(&[]);
	let run = |hub: &mut Hub, script: phone::Script| {
		script.run(&mut hub.app).expect("staged");
	};
	run(&mut hub, phone::Script::NoHost);
	run(&mut hub, phone::Script::Returning("can@devbox".to_owned()));
	let letters = |hub: &Hub| {
		foot(hub)
			.into_iter()
			.map(|(letter, _)| letter)
			.collect::<Vec<_>>()
	};
	assert_eq!(letters(&hub), ["X"], "it may still answer: only the way to another");
	hub.button(GamepadButton::R2, true);
	assert!(!hub.app.system.listening(), "there is nobody to talk to");
	hub.button(GamepadButton::R2, false);

	let host = crate::view::link::cold_host(&hub.app.session)
		.expect("on its way")
		.id;
	let failed = crate::session::hosts::HostState::Failed("no answer".to_owned());
	hub.app.session.set_host_state(host, failed);
	hub.app.render();
	assert_eq!(letters(&hub), ["Y", "X", "A"], "A tries again");
}

#[test]
fn nothing_goes_to_a_computer_that_does_not_answer() {
	let mut hub = Hub::remote(&[approval()]);
	hub.says(BLOCKED);
	hub.wait(needs::ARM_MS);
	let key = crate::needs::Key::Waits(sent_to(&hub));
	let allow = Act::Reply(key, needs::Act::Answer(Answer::Once));
	hub.link(HostState::Stalled);
	act_on(&mut hub.app, allow.clone());
	assert_eq!(hub.sent(), [] as [Json; 0], "it would land on what is asked by then");
	hub.say("Yes");
	hub.wait(2.0 * voice::LEAVE_MS);
	assert_eq!(hub.sent(), [] as [Json; 0]);
	let state = hub.state();
	assert_eq!((&state["said"]["stage"], &state["said"]["text"]), (&json!("draft"), &json!("Yes")));
	// Back with its question still up, the draft answers it.
	hub.link(HostState::Connected);
	hub.tap(GamepadButton::A);
	hub.wait(2.0 * voice::LEAVE_MS);
	let sent = hub.sent();
	assert_eq!((sent.len(), &sent[0]["act"]), (1, &json!("allow")), "{sent:?}");
}

#[test]
fn what_is_being_said_is_kept_when_the_computer_is_given_up_on() {
	let mut hub = Hub::remote(&[]);
	hub.button(GamepadButton::R2, true);
	hub.speech(SpeechEvent::Listening);
	hub.speech(SpeechEvent::Partial("Run the tests".to_owned()));
	hub.wait(600.0);
	hub.link(reconnecting());
	hub.wait(BLIP_MS);
	assert!(hub.app.system.listening(), "it may be right back");
	hub.wait(link::FAIL_MS);
	assert!(!hub.app.system.listening());
	let letters = |hub: &Hub| {
		foot(hub)
			.into_iter()
			.map(|(letter, _)| letter)
			.collect::<Vec<_>>()
	};
	assert_eq!(letters(&hub), ["", "X", "A"], "trying again is what is left to do");
	hub.button(GamepadButton::R2, false);
	hub.button(GamepadButton::R2, true);
	assert!(!hub.app.system.listening(), "nobody would hear it");
	hub.button(GamepadButton::R2, false);

	// It is connected to anew: its agents show nothing until then.
	hub.link(HostState::Connecting);
	hub.wait(BLIP_MS);
	hub.link(HostState::Connected);
	let state = hub.state();
	assert_eq!(
		(&state["said"]["stage"], &state["said"]["text"]),
		(&json!("draft"), &json!("Run the tests"))
	);
}

#[test]
fn a_computer_that_went_while_nobody_looked_has_time_to_come_back() {
	let mut hub = Hub::remote(&[]);
	let retry = |hub: &Hub| foot(hub).iter().any(|(letter, _)| *letter == "A");
	hub.link(reconnecting());
	hub.app
		.system_event(&SystemEvent::AppPhase(AppPhase::Background));
	hub.wait(2.0 * link::FAIL_MS);
	hub.app
		.system_event(&SystemEvent::AppPhase(AppPhase::Active));
	hub.wait(BLIP_MS);
	assert!(!retry(&hub), "{:?}", foot(&hub));
	hub.wait(link::FAIL_MS);
	assert!(retry(&hub));
}

#[test]
fn the_screens_look_again_when_they_have_more_to_say_of_a_lost_computer() {
	let lost = Lost { host: 1, since: 500.0, failed: false };
	let mut now = lost.since;
	let mut looks = Vec::new();
	while now < lost.since + link::FAIL_MS {
		now += lost.turns(now);
		looks.push(now - lost.since);
	}
	assert!(looks.contains(&BLIP_MS), "once it is said: {looks:?}");
	assert!(looks.contains(&link::FAIL_MS), "once it is given up on: {looks:?}");
	assert_eq!(lost.turns(now), REFRESH_MS);
}

/// The text of the first node `selector` finds on the upper screen.
fn above(hub: &Hub, selector: &str) -> String {
	let top = hub.app.duo.top;
	let found = hub.app.ui.query_all_in(top, selector).unwrap();
	found
		.first()
		.map_or_default(|&node| hub.app.ui.text_content(node))
}

#[test]
fn the_upper_screen_singles_out_a_computer_only_for_the_directional_pad() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	assert_eq!(above(&hub, ".du-tn-d"), "3 computers", "a touch alone sees the tailnet");
	assert_eq!(above(&hub, ".du-tn-s"), "");
	hub.tap(GamepadButton::Down);
	hub.wait(16.0);
	assert_eq!(above(&hub, ".du-tn-t"), "beta");
	assert_eq!(above(&hub, ".du-tn-s"), "Online");
	hub.tap(GamepadButton::Down);
	hub.wait(16.0);
	assert_eq!(above(&hub, ".du-tn-t"), "zed");
	assert_eq!(above(&hub, ".du-tn-s"), "Offline");
}

#[test]
fn getting_in_lists_its_steps_above_with_the_one_that_runs_noted() {
	let mut hub = Hub::new(&[]);
	machines(&mut hub);
	stage(&mut hub, "join alpha");
	assert_eq!(above(&hub, ".du-tn-t"), "alpha");
	stage(&mut hub, "step install \"Downloading Tern 1.0.2 on alpha…\"");
	assert_eq!(
		above(&hub, ".du-tn-step[data-at='now'] .du-tn-step-n"),
		"Downloading Tern 1.0.2 on alpha…"
	);
	assert_eq!(above(&hub, ".du-tn-d"), "", "the steps say what the sentence would");
}
