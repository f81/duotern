//! Signed manifests: the pinned release key, and every refusal on
//! manifests signed with a test key (trusted in tests only).

use std::{fmt::Write as _, sync::LazyLock};

use rsa::{
	RsaPrivateKey,
	pkcs8::DecodePrivateKey as _,
	signature::{SignatureEncoding as _, Signer as _},
};
use stencil_encoding::hex;

use super::*;

/// The test release key (RSA 2048, PKCS #8 DER in base64), trusted under
/// `cfg(test)` only ([`test_keys`]).
const TRUSTED_KEY: &str = "
	MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDKvIC48SgwuUPYyhpwNLhsmBox
	wF5HAIBtg2plHne3NSRJ1mA2IpigSZwjCeiFfJjm854qyJ1WjIWtLnvcSsBOwWde4np3TI0LaMwq
	qLEFe9EuLwJo0i/3DXEjnMy2QSJz4eYgapo8xdSwRdB13wP6JNWFtUC6Rc3klXkkwxCvuXGNK2Cd
	ouDESz1nNRdxsFt3lyX1AZLmfU8/64lEcYITV+iXp3FOBIyVzuLze1SVZxxFBpw8kxlXzs9Y0po2
	uknphb+lyBsXn8BHDIquyCl4jMtM+mhPHvVgpMmTtkvzCs0d9nF0KwyF7MgAmACd3NSJNNGwAMGh
	4jkWAuKCee7LAgMBAAECggEACV5ZonI+dbXx/TAltZ6yEQ6cU0U89hH/XVAv1/lm9dfmU+UssAO8
	Qtfz96iLDrQZyr5iRj7cCnZW7RBTV/Q6W8lTMg7MMvweHnNaz/PYrlSw723rshVYcxWzbz5dNWTg
	JzO+syvJ8doAgJ7RSckjAWm3VkTwd0snfxMrNHgxKrWViDnUF7iFgCB8NodrpcW01PoN8m28m1m2
	G0Abnu4bk7T3umF0Fw0brHvdDflwLkycg7rrSk3nX2kf4PFOadO9/pYsEVnZTRv03mh8CNcgIxbH
	cb+i1GvpcL4g1nWPHAWP0TURZLL62MLORPvuZYqnXCqE/akvEzj+21CrfoGPXQKBgQDskcUoacfH
	XstB9Ao1yaWrW1HzNWoevQz6Dm0tzLa1+l1p9UWdbbFIMuuCWnYF9n2G+5CqPt9RZj0LX+YpFdvI
	X3/6Z2vuWpbwtwnKedvxLAILyWF2GH1jnHtqekOb0B/oaa8jvfRNngTQrK82R1reAGXol5+8Kug+
	FuzGc4Qa5QKBgQDbY1dQtlGXi5/SSEyi6yvQo5znpQiYNOh0OBxwmNiixyY+nYxu8lsRMgbK0uHg
	NEC1FXAcaAZk+W5Sp2DlAhZE0ZA30ox4kM2kNb6qn8FoQHYT33me/QuqpbmSyEPv3YvEpPz+MD55
	83lQOqj65yJ+jxLcD/QViI2FeRqFc+1X7wKBgQCwWxr3PaRI5EnyKNNTtbdjPvigrjkmIRkDcK3D
	btDmaHYq/0WeTp/SiuM2kelaGJ8LeY4m3CfurqDjUeJqznjBry/gpCi5z56mZE1QO/fSmlQMJVwa
	hbc0AvueLPcpuMWQpPiDVKBDHIHKbnFPrXH3/aP6+M2DoRjw8HYimwroYQKBgQCELzvJzsAkfiUC
	rzs1olqY8Cu2ypH+G0q/05sXIJDOqw1ZBtY5dt714l2DUUJ1MyaVtOACzY6kwkD9ngnckcBXIKkz
	aTHn5t9whE1oQq9moAhE+w4thCvGWuoQDYgZezQefIZOpUTPd6ptc5qi6ia3eH8Vhqs7WjZi6E/Z
	frrPkwKBgG1v1A8ccn7kPSw0dvQ0kOPJAeKL4qJu3L71M/E/Hu/G48KWU0NG3Ob1YZp87rLnxnpE
	Oxc1wR2IX0VLy0JC1+WvZVpDIC23fqNqwE8fTaR71RveIMYKVonnnSYOi+jc8GCEsEhC94mG42b5
	DQ9iB6Atc9f01swwdZD6mRW5QZ0n
";

/// A key no one trusts.
const UNTRUSTED_KEY: &str = "
	MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCjEE3z8MVDuHgoLmoJOXvnK3bf
	FTcsfgXU5SDDjwojVMxjdQDbyBz2jC0FuIlOyMc6Y+Z0wKAyn5T2azmGxntiNXfPriUdNPGwZNyO
	fj8SkkTkcTjrzrKEumRL5B5tELkdHUX0oDP2AcIYk5pmW6kkMSa5zUEH9fzd7HcKaDriwQ96iQuC
	MsXDwOd9eCPcLgRFI/uiJenjEoqLMNxWgfTlo4vDy4dtCCZ/1ggG5+W+KV9cQqNwiW72JwjxZX4J
	6A2WrzMvbo8KoAR3uxVEkt70X9/CUO7lEX2XqC7f66UsqbPN0HCwkP0GIaYS0lp+JWyKBjpiN/p2
	w0cVkgH3Vp/dAgMBAAECggEALogRDpr217/UvfacuJwoQMvU5IzrzSz7IgjuZA+132Yr2vfA8na0
	2SAgGuFRgWNnAsEOOuPa8wc53WW0qUKLY/eJBIEXwzFgBKuLirf47KZDtYKfsR6vL5P22fczPYFH
	qci4NTngCgPvbM72AN6IMjU6bUvmkkx+R5/aSmR65UiogUy1cClJdaNKH1pbAQfQBTrtK8f324rc
	7SnjiQu4YtmevSut/X6IRmo4PZCUvBavaYwcbABSY6sSDO56b9KFTdXd8sEPOTL82K0t6BH0iGXt
	3360bTNHMGuYkaNPBg/0w39oo+dgAmn3qKVP6CBKJ+A5YEpMtujGFG8X7BTTGwKBgQDYmIYxdg2p
	DRbyjE45O24t26Tw23WRhuqQJzxFIjPI20/m32hlN9QWnjJgTi62tESdLIq2P4N1U+20tQAX0DCY
	nSFqoXQrH9dG02+XkDblpWC/6IHBB4pUxoCcrVPEG8tuMXRqgbwA3IyZSYFfzfZu0oB7camLycBn
	3u0WT7MJewKBgQDAuqOvMlVew0LO/rIDDpqhf2fjkZhcTx1XpQcDUaMHi5Gjork0y3UgtmIHei6U
	xWOuN9spaeBOImmndqQrvHcY+0o7gRAKEwozIUeTLcKASdYhOIHG+afQwS7JAtB8myG0fX7vdlI7
	OPY7b6KK+2oImqCNQ1YtqkYMsQMpopPghwKBgQDAyysPlbRdGICnjwoF2YeeHBd6KO5ChiP+Al6c
	bvBHRieeKpgDGKmZJGFU5eKg0F8OxFoIFQrPgdBhfIdDqxXGkn7vKh18UVBPA98dusmSqh0vVSdC
	CZMxGKvcSk/4jIEMacrlDuuonKgtvYcCHxPO22Jv/uFaw0+XZZAFvxVvRwKBgBeR+9i+UCCBwtbr
	4Ttses7LdRoowThw2IbSgPQP9N9EW3Bmwz3IsC9q/rwpXi8FoPY6kIwVDcCghslbQiKzLuGYQfDb
	DOoef/3W0RkX3JSx8wUnEwARoktuhNlChdrnYgzf2DlTACWMBtkoAvn6W3Jn7sC3/n8hNuXwdBGQ
	d4NbAoGAVfv67HUXXB+Vh7wz4A/GEz3rx6Rw94xNGeyzxfZmniYSL3+2rR3lwSdfn8UoH7URl8qJ
	J3TZaQo0BUfrliG2yTXKMQAQ6y2KwhzrgksBTR2TwAltoODSn9/ssUJY+/fslRlxe+2eGADK3itw
	WQTEDCeeP4UjzFMnK8x4IyzlvlA=
";

fn private(base64: &str) -> RsaPrivateKey {
	let der = STANDARD
		.decode(base64.split_whitespace().collect::<String>())
		.expect("base64");
	RsaPrivateKey::from_pkcs8_der(&der).expect("key")
}

static TRUSTED_PRIVATE: LazyLock<RsaPrivateKey> = LazyLock::new(|| private(TRUSTED_KEY));
static UNTRUSTED_PRIVATE: LazyLock<RsaPrivateKey> = LazyLock::new(|| private(UNTRUSTED_KEY));

/// The test release key's public half.
pub fn trusted_test_key() -> RsaPublicKey {
	TRUSTED_PRIVATE.to_public_key()
}

fn sign_with(key: &RsaPrivateKey, manifest: &[u8]) -> Vec<u8> {
	pkcs1v15::SigningKey::<rsa::sha2::Sha256>::new(key.clone())
		.sign(&[CONTEXT, manifest].concat())
		.to_vec()
}

/// The test release key's signature over `manifest`.
pub fn sign(manifest: &[u8]) -> Vec<u8> {
	sign_with(&TRUSTED_PRIVATE, manifest)
}

/// A manifest of `product` `version` on `channel` listing `files` (name,
/// target, size, SHA-256), as CI writes it.
pub fn manifest(
	product: &str,
	version: &str,
	channel: &str,
	files: &[(&str, &str, u64, &str)],
) -> Vec<u8> {
	let mut out = format!(
		"product {product}\nversion {version}\nchannel {channel}\nsource stencil-hq/tern@{}\n",
		"a".repeat(40)
	);
	for (name, target, size, sha256) in files {
		let _ = writeln!(out, "file {sha256} {size} {target} {name}");
	}
	out.into_bytes()
}

/// The stable manifest of `product` `version` listing `bytes` as `name` for
/// `target`.
pub fn listing(product: &str, version: &str, name: &str, target: &str, bytes: &[u8]) -> Vec<u8> {
	let sha = hex::encode(&Sha256::digest(bytes));
	manifest(product, version, "stable", &[(name, target, bytes.len() as u64, &sha)])
}

const SHA: &str = "4ad3e7e4e4c3b7b1b09d5a0f6f1b2d3c4e5f60718293a4b5c6d7e8f901234567";

fn omp(channel: &str) -> Vec<u8> {
	manifest("omp", "19.5.0", channel, &[
		("omp-darwin-arm64", "macos-arm64", 205_765_664, SHA),
		("omp-linux-x64", "linux-x86_64", 210_000_000, SHA),
	])
}

fn wanted<'a>() -> Wanted<'a> {
	Wanted {
		product: "omp",
		version: "19.5.0",
		stable:  true,
		target:  "macos-arm64",
		name:    "omp-darwin-arm64",
	}
}

#[test]
fn the_pinned_key_is_stencils_release_key() {
	let spki = pem_der(KEYS[0]).expect("pem");
	assert_eq!(
		hex::encode(&Sha256::digest(&spki)),
		"180505705a13dba0720635eca51042e9c266734d6a060a3b36732fb2d5e97ad2"
	);
	assert_eq!(KEYS.len(), 1);
	assert!(pem_key(KEYS[0]).is_some());
}

#[test]
fn a_signed_manifest_gives_the_file_for_the_target() {
	let bytes = omp("stable");
	let manifest = verify(&bytes, &sign(&bytes)).expect("verified");
	assert_eq!(manifest.source, format!("stencil-hq/tern@{}", "a".repeat(40)));
	let file = manifest.file(wanted()).expect("listed");
	assert_eq!((file.size, file.sha256.as_str()), (205_765_664, SHA));
}

#[test]
fn lines_come_in_any_order_and_unknown_keys_are_skipped() {
	let text = String::from_utf8(omp("stable")).expect("ascii");
	let mut lines: Vec<&str> = text.lines().collect();
	lines.reverse();
	let bytes = format!("built-by ci\n{}\nnotes later addition\n", lines.join("\n")).into_bytes();
	let manifest = verify(&bytes, &sign(&bytes)).expect("verified");
	assert_eq!(manifest.version, "19.5.0");
	assert_eq!(manifest.files.len(), 2);
}

#[test]
fn a_signature_that_doesnt_verify_is_refused() {
	let bytes = omp("stable");
	assert_eq!(verify(&bytes, &sign_with(&UNTRUSTED_PRIVATE, &bytes)), Err(Refusal::Untrusted));
	let mut tampered = bytes.clone();
	tampered[9] ^= 1;
	assert_eq!(verify(&tampered, &sign(&bytes)), Err(Refusal::Untrusted));
	// Signed without the context: a signature meant for something else.
	let bare = pkcs1v15::SigningKey::<rsa::sha2::Sha256>::new(TRUSTED_PRIVATE.clone())
		.sign(&bytes)
		.to_vec();
	assert_eq!(verify(&bytes, &bare), Err(Refusal::Untrusted));
	assert_eq!(verify(&bytes, &[]), Err(Refusal::Size));
	assert_eq!(verify(&bytes, &[1; 1025]), Err(Refusal::Size));
	let huge = [bytes.as_slice(), &vec![b'x'; 64 * 1024]].concat();
	assert_eq!(verify(&huge, &sign(&huge)), Err(Refusal::Size));
	assert_eq!(verify(&[], &sign(&[])), Err(Refusal::Size));
}

#[test]
fn a_manifest_for_another_build_is_refused() {
	let check = |bytes: Vec<u8>, wanted: Wanted<'_>| {
		verify(&bytes, &sign(&bytes))
			.expect("verified")
			.file(wanted)
			.cloned()
	};
	let abkit =
		manifest("abkit", "19.5.0", "stable", &[("omp-darwin-arm64", "macos-arm64", 1, SHA)]);
	assert!(matches!(check(abkit, wanted()), Err(Refusal::Product { .. })));
	let older = manifest("omp", "19.4.10", "stable", &[("omp-darwin-arm64", "macos-arm64", 1, SHA)]);
	assert!(matches!(check(older, wanted()), Err(Refusal::Version { .. })));
	assert_eq!(check(omp("canary"), wanted()), Err(Refusal::Channel));
	// A canary build is fine when that exact version was asked for.
	assert!(check(omp("canary"), Wanted { stable: false, ..wanted() }).is_ok());
	let linux = Wanted { target: "linux-arm64", ..wanted() };
	assert!(matches!(check(omp("stable"), linux), Err(Refusal::Missing { .. })));
	let other = Wanted { name: "omp-darwin-x64", ..wanted() };
	assert!(matches!(check(omp("stable"), other), Err(Refusal::Missing { .. })));
}

#[test]
fn a_malformed_signed_manifest_is_refused() {
	let text = String::from_utf8(omp("stable")).expect("ascii");
	let edits: [(&str, String); 14] = [
		("a repeated version", format!("{text}version 19.5.1\n")),
		("a repeated product", format!("product omp\n{text}")),
		("no channel", text.replace("channel stable\n", "")),
		("no source", text.replace("source ", "sourced ")),
		("a bad channel", text.replace("channel stable", "channel nightly")),
		("a bad version", text.replace("version 19.5.0", "version 19.5")),
		("a bad source", text.replace(&"a".repeat(40), "main")),
		("a zero-padded size", text.replace(" 205765664 ", " 0205765664 ")),
		("a file listed twice", format!("{text}file {SHA} 1 macos-arm64 omp-darwin-arm64\n")),
		("a path for a name", format!("{text}file {SHA} 1 macos-arm64 ../omp\n")),
		("no trailing newline", text.trim_end().to_owned()),
		("an empty line", format!("{text}\n")),
		("a double space", text.replace("product omp", "product  omp")),
		("a CR", text.replace('\n', "\r\n")),
	];
	for (case, bytes) in edits {
		let bytes = bytes.into_bytes();
		assert!(matches!(verify(&bytes, &sign(&bytes)), Err(Refusal::Malformed(_))), "{case}");
	}
	let no_files = manifest("omp", "19.5.0", "stable", &[]);
	assert!(matches!(verify(&no_files, &sign(&no_files)), Err(Refusal::Malformed(_))));
}

#[test]
fn tree_lines_give_each_targets_tree_digest_once() {
	let text = String::from_utf8(omp("stable")).expect("ascii");
	let tree = |digest: &str, target: &str| format!("tree {digest} {target}\n");
	let bytes =
		format!("{text}{}{}", tree(SHA, "macos-arm64"), tree(&"b".repeat(64), "linux-x86_64"));
	let manifest = verify(bytes.as_bytes(), &sign(bytes.as_bytes())).expect("verified");
	assert_eq!(manifest.trees, [
		(String::from("macos-arm64"), String::from(SHA)),
		(String::from("linux-x86_64"), "b".repeat(64)),
	]);
	for bad in [
		format!("{text}{}{}", tree(SHA, "macos-arm64"), tree(&"b".repeat(64), "macos-arm64")),
		format!("{text}tree {SHA}\n"),
		format!("{text}tree {SHA} macos-arm64 extra\n"),
		format!("{text}tree {} macos-arm64\n", SHA.to_ascii_uppercase()),
		format!("{text}tree {SHA} macos\n"),
	] {
		let bytes = bad.into_bytes();
		assert!(matches!(verify(&bytes, &sign(&bytes)), Err(Refusal::Malformed(_))), "{bytes:?}");
	}
}

#[test]
fn an_exact_version_needs_a_signature_from_its_floor_on() {
	assert!(!required("19.4.10", "19.4.11"));
	assert!(required("19.4.11", "19.4.11"));
	assert!(required("19.5.0", "19.4.11"));
	assert!(required("99.99.99", "19.4.11"));
}

#[test]
fn versions_order_as_semver_does() {
	use Ordering::{Equal, Greater, Less};
	for (a, b, order) in [
		("18.10.0", "18.9.9", Greater),
		("18.9.0", "18.9", Equal),
		("1.0.0", "1.0.0-rc.1", Greater),
		("1.0.0-rc.2", "1.0.0-rc.10", Less),
		("1.0.0-alpha", "1.0.0-1", Greater),
		("1.0.0-canary.1", "1.0.0-canary", Greater),
		("2.0.0+build.5", "2.0.0", Equal),
	] {
		assert_eq!(compare_versions(a, b), order, "{a} vs {b}");
	}
}
