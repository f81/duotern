//! What a spoken reply to an agent's question means.
//!
//! The whole of what was said is matched against the answers the question
//! takes ([`read`], [`picks`]): a yes or a no, an option by its name or its
//! number. Anything more ("yes, but don't push") is no answer but something to
//! tell the agent.

use stencil_textbuf::segment::is_word_char;

use crate::{
	attention::{Answer, Prompt},
	i18n::t,
};

/// The answer to `prompt` that `said` gives; `None` when it says something
/// else.
pub fn read(said: &str, prompt: &Prompt) -> Option<Answer> {
	let said = plain(said);
	option(&said, &prompt.options, false)
		.and_then(|at| u8::try_from(at).ok())
		.map(Answer::Option)
		.or_else(|| word(&said))
		.filter(|&answer| !prompt.events(answer).is_empty())
}

/// Which of `options` `said` picks: the one it names or counts to, or, where
/// `many` can be picked, each it lists ("one and three", "all of them").
/// None when any part of it says something else.
pub fn picks(said: &str, options: &[String], many: bool) -> Vec<usize> {
	let whole = plain(said);
	if let Some(at) = option(&whole, options, many) {
		return vec![at];
	}
	if !many {
		return Vec::new();
	}
	if says(said, "duo.hear.all") {
		return (0..options.len()).collect();
	}
	let mut picks = Vec::new();
	for part in said.split([',', ';', '،', '؛', '、', '，']) {
		let part = plain(part);
		let words: Vec<&str> = part.split_whitespace().collect();
		for named in words.split(|word| listed(word, "duo.hear.and").is_some()) {
			if named.is_empty() {
				continue;
			}
			// "one two" lists them as "one and two" does.
			let counts = || -> Option<Vec<usize>> {
				let each = named.iter().map(|word| count(word));
				each.map(|at| at.filter(|&at| at < options.len())).collect()
			};
			let Some(more) = option(&named.join(" "), options, true)
				.map(|at| vec![at])
				.or_else(counts)
			else {
				return Vec::new();
			};
			picks.extend(more);
		}
	}
	picks.sort_unstable();
	picks.dedup();
	picks
}

/// The yes or no `said` is.
pub fn word(said: &str) -> Option<Answer> {
	if says(said, "duo.hear.always") {
		Some(Answer::Session)
	} else if says(said, "duo.hear.yes") {
		Some(Answer::Once)
	} else {
		says(said, "duo.hear.no").then_some(Answer::Deny)
	}
}

/// Whether all of `said` is in the list `key`.
pub fn says(said: &str, key: &str) -> bool {
	listed(&plain(said), key).is_some()
}

/// Whether a mere yes can mean option `at` of `options`, which the question
/// stands on: where that is a yes, or none is one, and never where it is a
/// no.
pub fn agrees(options: &[String], at: usize) -> bool {
	let begins = |option: &str, key: &str| {
		let (option, list) = (plain(option), t(key));
		list
			.split([',', '|'])
			.any(|words| opens(&option, &plain(words)))
	};
	let yes = |option: &String| begins(option, "duo.hear.yes");
	options.get(at).is_some_and(|stands| {
		!begins(stands, "duo.hear.no") && (yes(stands) || !options.iter().any(yes))
	})
}

/// Which of `options` `said` picks: the one called that, else the only one
/// that begins so ("yes" is "Yes, delete it"), else the one it counts to,
/// else the only one with those words in its name. A mere yes, no or "done"
/// is no word in a name: "no" is not "Keep the files, no store". Where `many`
/// can be picked, "done" and "all" are not how a name begins either, and
/// "skip" never is.
fn option(said: &str, options: &[String], many: bool) -> Option<usize> {
	let names: Vec<String> = options.iter().map(|option| plain(option)).collect();
	let only = |test: &dyn Fn(&str) -> bool| {
		let mut hits = names.iter().enumerate().filter(|(_, name)| test(name));
		hits
			.next()
			.filter(|_| hits.next().is_none())
			.map(|(at, _)| at)
	};
	let skips = || says(said, "duo.hear.skip");
	let goes = || says(said, "duo.hear.next") || says(said, "duo.hear.all");
	only(&|name| name == said)
		.or_else(|| only(&|name| opens(name, said)).filter(|_| !(skips() || many && goes())))
		.or_else(|| count(said).filter(|&at| at < options.len()))
		.or_else(|| {
			let part = format!(" {said} ");
			only(&|name| format!(" {name} ").contains(&part))
				.filter(|_| !(word(said).is_some() || skips() || goes()))
		})
}

/// Whether `name` begins with the words `said`.
fn opens(name: &str, said: &str) -> bool {
	name
		.strip_prefix(said)
		.is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Which option (from 0) `said` counts to: "two", "the second one",
/// "option 2".
fn count(said: &str) -> Option<usize> {
	let number = |said: &str| {
		let digits = said.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
		digits.or_else(|| listed(said, "duo.hear.numbers"))
	};
	let ordinal = |said: &str| listed(said, "duo.hear.ordinals");
	let mut words: Vec<&str> = said
		.split(' ')
		.filter(|word| listed(word, "duo.hear.filler").is_none())
		.collect();
	let all = words.join(" ");
	number(&all).or_else(|| ordinal(&all)).or_else(|| {
		words.pop_if(|one| number(one) == Some(0))?;
		ordinal(&words.join(" "))
	})
}

/// Where `said` is in the list `key`: comma-separated entries, each with `|`
/// between the ways to say it.
fn listed(said: &str, key: &str) -> Option<usize> {
	let list = t(key);
	let mut entries = list.split(',');
	entries.position(|entry| entry.split('|').any(|words| plain(words) == said))
}

/// `text` as speech compares: lowercase words, nothing between them but a
/// space.
fn plain(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut apart = false;
	for c in text.chars().flat_map(char::to_lowercase) {
		let c = match c {
			// The same word with or without: joiners, and the dot `İ` keeps.
			'\u{200C}' | '\u{200D}' | '\u{307}' => continue,
			'’' | 'ʼ' => '\'',
			c => c,
		};
		if c == '_' || c != '\'' && !is_word_char(c) {
			apart = true;
			continue;
		}
		if std::mem::take(&mut apart) && !out.is_empty() {
			out.push(' ');
		}
		out.push(c);
	}
	out
}

#[cfg(test)]
mod tests {
	use stencil_i18n::with_locale;

	use super::*;
	use crate::{
		attention::{AskKind, PromptAction},
		i18n::t_for,
	};

	fn approval(scopes: bool) -> Prompt {
		Prompt {
			kind: AskKind::Permission,
			text: "Bash git push?".to_owned(),
			short: String::new(),
			detail: None,
			options: Vec::new(),
			scopes,
			action: PromptAction::ToolApproval {
				surface: "s".to_owned(),
				node: "n".to_owned(),
				scopes,
			},
		}
	}

	fn question(options: &[&str]) -> Prompt {
		Prompt {
			kind:    AskKind::Question,
			text:    "Which store?".to_owned(),
			short:   String::new(),
			detail:  None,
			options: options.iter().map(|&option| option.to_owned()).collect(),
			scopes:  false,
			action:  PromptAction::AskOverlay {
				surface:       "s".to_owned(),
				list_id:       "l".to_owned(),
				option_ids:    options.iter().map(|&option| option.to_owned()).collect(),
				submit_btn_id: "ok".to_owned(),
				cancel_btn_id: Some("no".to_owned()),
			},
		}
	}

	#[test]
	fn a_yes_or_a_no_answers_an_approval_and_anything_more_does_not() {
		crate::i18n::init();
		let prompt = approval(true);
		assert_eq!(read("Yes.", &prompt), Some(Answer::Once));
		assert_eq!(read("go ahead", &prompt), Some(Answer::Once));
		assert_eq!(read("Always allow", &prompt), Some(Answer::Session));
		assert_eq!(read("No!", &prompt), Some(Answer::Deny));
		assert_eq!(read("yes, but don't push", &prompt), None);
		assert_eq!(read("two", &prompt), None, "an approval has no options");
	}

	#[test]
	fn an_option_is_named_or_counted() {
		crate::i18n::init();
		let prompt = question(&["Postgres (recommended)", "SQLite", "Keep the files, no store"]);
		let picks = |said: &str| read(said, &prompt);
		assert_eq!(picks("postgres"), Some(Answer::Option(0)));
		assert_eq!(picks("SQLite."), Some(Answer::Option(1)));
		assert_eq!(picks("two"), Some(Answer::Option(1)));
		assert_eq!(picks("option 3"), Some(Answer::Option(2)));
		assert_eq!(picks("The first one"), Some(Answer::Option(0)));
		assert_eq!(picks("four"), None, "there is no fourth");
		assert_eq!(picks("use redis instead"), None);
		assert_eq!(picks("no"), Some(Answer::Deny), "not the option that has a no in it");
		// A word two options share picks neither.
		assert_eq!(read("store", &question(&["New store", "Old store"])), None);
		// A number counts, whatever the names have in them.
		let crates = question(&["Split into two crates", "Keep one crate"]);
		assert_eq!(read("two", &crates), Some(Answer::Option(1)));
		assert_eq!(read("one", &crates), Some(Answer::Option(0)));
		assert_eq!(read("two crates", &crates), Some(Answer::Option(0)));
		// But for the one that begins with it.
		let workers = question(&["2 workers", "4 workers", "8 workers"]);
		assert_eq!(read("2", &workers), Some(Answer::Option(0)));
		assert_eq!(read("the second one", &workers), Some(Answer::Option(1)));
	}

	#[test]
	fn a_yes_or_a_no_picks_the_option_that_begins_so() {
		crate::i18n::init();
		let delete = question(&["No, keep it", "Yes, delete it"]);
		assert_eq!(read("Yes", &delete), Some(Answer::Option(1)));
		assert_eq!(read("no", &delete), Some(Answer::Option(0)));
		let names = |options: &[&str]| options.iter().map(|&o| o.to_owned()).collect::<Vec<_>>();
		let plan = names(&["Approve and execute", "Approve and compact context", "Refine plan"]);
		assert_eq!([0, 1, 2].map(|at| agrees(&plan, at)), [true, true, false]);
		assert!(!agrees(&names(&["Don't push", "Push to a branch"]), 0));
		assert!(agrees(&names(&["Postgres", "SQLite"]), 1));
	}

	#[test]
	fn what_goes_on_or_picks_all_picks_no_option_that_has_it_in_its_name() {
		crate::i18n::init();
		let options = ["Mark done", "Fix all of them", "Leave it"].map(str::to_owned);
		assert_eq!(picks("done", &options, true), [] as [usize; 0]);
		assert_eq!(picks("all of them", &options, true), [0, 1, 2]);
		assert_eq!(picks("mark done", &options, true), [0]);
	}

	#[test]
	fn every_language_answers_and_counts() {
		crate::i18n::init();
		let options: Vec<String> = (1..=9).map(|n| format!("Choice {n}")).collect();
		for locale in crate::i18n::CATALOG.locales() {
			let list = |key: &str| t_for(&locale, key).into_owned();
			with_locale(locale.clone(), || {
				for (key, answer) in [
					("duo.hear.always", Answer::Session),
					("duo.hear.yes", Answer::Once),
					("duo.hear.no", Answer::Deny),
				] {
					for said in list(key).split([',', '|']) {
						assert_eq!(word(said), Some(answer), "{locale} {key}: {said}");
					}
				}
				for key in ["duo.hear.numbers", "duo.hear.ordinals"] {
					let list = list(key);
					assert_eq!(list.split(',').count(), 9, "{locale} {key}");
					for (at, entry) in list.split(',').enumerate() {
						for said in entry.split('|') {
							assert_eq!(picks(said, &options, false), [at], "{locale} {key}: {said}");
						}
					}
				}
			});
		}
	}

	#[test]
	fn an_option_that_says_yes_wins_over_the_word() {
		crate::i18n::init();
		assert_eq!(read("yes", &question(&["No", "Yes"])), Some(Answer::Option(1)));
	}
}
