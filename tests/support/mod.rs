/// Both the library and executable integration tests opt in here. Never use
/// the service's DB_URL or let a runner inherit access to a test database.
pub fn test_db_url() -> String {
    assert!(
        std::env::var_os("GITHUB_ACTIONS").is_none(),
        "PostgreSQL integration tests are local only"
    );
    std::env::var("TIKTOK_APP_TEST_DB_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("set TIKTOK_APP_TEST_DB_URL to a disposable database")
}
