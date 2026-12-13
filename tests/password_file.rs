use opencode_board::parse_opencode_password;

#[test]
fn json_password_is_extracted() {
    assert_eq!(
        parse_opencode_password(r#"{"password":"s3cret"}"#),
        Some("s3cret".to_owned())
    );
}

#[test]
fn json_with_extra_keys_and_whitespace_extracts_password() {
    let content = "{\n \"password\": \"abc\", \"url\":\"http://x\"}";
    assert_eq!(
        parse_opencode_password(content),
        Some("abc".to_owned())
    );
}

#[test]
fn raw_password_fallback_is_trimmed() {
    assert_eq!(
        parse_opencode_password("  s3cret\n"),
        Some("s3cret".to_owned())
    );
}

#[test]
fn empty_or_whitespace_only_returns_none() {
    assert_eq!(parse_opencode_password(""), None);
    assert_eq!(parse_opencode_password("  \n\t  "), None);
}

#[test]
fn json_without_password_key_returns_none() {
    assert_eq!(parse_opencode_password(r#"{"url":"http://x"}"#), None);
}

#[test]
fn json_with_empty_password_returns_none() {
    assert_eq!(parse_opencode_password(r#"{"password":""}"#), None);
}
