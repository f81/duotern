stencil_i18n::catalog! {
	domain: "stencil-tailnet",
	files: ["locales/messages.toml"],
}

#[cfg(test)]
mod tests {
	use super::CATALOG;

	#[test]
	fn validates_catalog() {
		assert!(CATALOG.validate().is_ok());
	}
}
