use super::*;

#[test]
fn synthetic_dns_sd_records_expose_only_the_approved_endpoint_and_protocol() {
    let info = record(&Controller::parse("https://pool.example.test:17443/").unwrap()).unwrap();
    assert_eq!(info.get_type(), SERVICE);
    assert_eq!(info.get_port(), 17443);
    assert_eq!(
        info.get_property_val_str("api"),
        Some("https://pool.example.test:17443")
    );
    assert_eq!(info.get_property_val_str("v"), Some(VERSION));
    assert_eq!(info.get_properties().iter().count(), 2);
    let mut records = Records::default();
    for name in ["a", "b"] {
        records.resolved(
            name,
            info.get_property_val_str("v"),
            info.get_property_val_str("api"),
            info.get_port(),
        );
    }
    let entries = records.finish();
    assert_eq!(entries.len(), 1);
    let trust = Trusted::parse("pool.example.test:17443").unwrap();
    assert_eq!(
        trust.select(&entries).unwrap(),
        "https://pool.example.test:17443"
    );
    for other in [
        "pool.example.test:443",
        "fake.pool.example.test:17443",
        "pool.example.test.evil:17443",
    ] {
        assert!(Trusted::parse(other).unwrap().select(&entries).is_err());
    }
}

#[test]
fn invalid_updates_supersede_previous_announcements() {
    let mut records = Records::default();
    let good = Some("https://pool.example.test");
    records.resolved("a", Some(VERSION), good, 443);
    records.resolved("a", Some("0"), good, 443);
    records.resolved("b", Some(VERSION), good, 17443);
    records.resolved("c", Some(VERSION), Some("http://pool.example.test"), 80);
    records.resolved("d", Some(VERSION), None, 443);
    assert!(records.finish().is_empty());
}

#[test]
fn only_direct_loopback_can_use_http_and_trust_is_unambiguous() {
    for target in [
        "http://localhost:8080",
        "http://[::1]",
        "http://127.0.0.1:8080",
    ] {
        assert!(explicit_controller(target).is_ok());
        assert!(Controller::parse(target).is_err());
    }
    for bad in [
        "https://localhost.",
        "https://pool.localhost",
        "https://0.0.0.0",
        "https://[::]",
        "https://[::ffff:127.0.0.1]",
        "https://224.0.0.1",
    ] {
        assert!(Controller::parse(bad).is_err());
    }
    for bad in [
        "http://pool.example.test",
        "http://localhost.evil",
        "https://host:0",
        "https://user:pass@host",
        "https://host?q=secret",
        "https://host#evil",
        "https://host/foo/..",
        "https://host\\foo",
    ] {
        assert!(Controller::parse(bad).is_err());
        assert!(explicit_controller(bad).is_err());
    }
    for bad in [
        "example.test",
        "https://host:443",
        "host:443/path",
        "host:0443",
        "host:443@evil:443",
    ] {
        assert!(Trusted::parse(bad).is_err());
    }
    let controller = Controller::parse("https://[fd00::1]").unwrap();
    assert_eq!(controller.authority(), "[fd00::1]:443");
    let trusted = Trusted::parse("[fd00::1]:443").unwrap();
    assert_eq!(trusted.select(&[controller]).unwrap(), "https://[fd00::1]");
}
