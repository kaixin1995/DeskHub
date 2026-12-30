use deskhub_win32::{dpapi_protect_current_user, dpapi_unprotect, get_all_monitors, normalize_rdp_size};

#[test]
fn redline_13_rdp_size_clamped_and_even() {
    assert_eq!(normalize_rdp_size(1921, 1081), (1920, 1080));
    assert_eq!(normalize_rdp_size(1366, 768), (1364, 768));
    assert_eq!(normalize_rdp_size(50, 99999), (200, 8192));
    assert_eq!(normalize_rdp_size(2560, 1440), (2560, 1440));
}

#[test]
fn dpapi_roundtrip_and_entropy_isolation() {
    let cipher = dpapi_protect_current_user(b"DeskHubWin32Test", Some(b"entropy-v1")).unwrap();
    let plain = dpapi_unprotect(&cipher, Some(b"entropy-v1"), false).unwrap();
    assert_eq!(plain, b"DeskHubWin32Test");
    assert!(dpapi_unprotect(&cipher, Some(b"wrong-entropy"), false).is_err());
}

#[test]
fn enumerates_physical_monitors() {
    let monitors = get_all_monitors();
    assert!(!monitors.is_empty());
    assert!(monitors[0].bounds.width() > 0);
    assert!(monitors[0].bounds.height() > 0);
}
