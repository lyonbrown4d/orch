mod value;

pub fn decimal() -> String {
    itoa::Buffer::new().format(value::INPUT).to_owned()
}

#[test]
fn matches_current_input() {
    if std::path::Path::new("overlap.txt").exists() {
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    let actual = decimal();
    std::fs::write("observed.txt", &actual).unwrap();
    let expected = std::fs::read_to_string("expected.txt").unwrap();
    assert_eq!(actual, expected.trim());
}
