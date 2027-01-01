pub(super) fn loopback_port(binding: &str) -> Option<u16> {
    let port = binding.trim().strip_prefix("127.0.0.1:")?;
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse().ok().filter(|&value| value != 0)
}

#[test]
fn only_an_ephemeral_ipv4_loopback_binding_is_accepted() {
    assert_eq!(loopback_port("127.0.0.1:49153\n"), Some(49153));
    for invalid in [
        "0.0.0.0:49153",
        "[::1]:49153",
        "127.0.0.2:49153",
        "192.0.2.1:49153",
        "localhost:49153",
        "http://127.0.0.1:49153",
        "127.0.0.1:0",
        "127.0.0.1:65536",
        "127.0.0.1:49153\n0.0.0.0:49153",
    ] {
        assert_eq!(loopback_port(invalid), None, "accepted {invalid}");
    }
}
