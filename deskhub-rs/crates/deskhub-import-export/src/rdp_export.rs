use deskhub_domain::{AudioRedirection, KeyboardHookMode, ResolutionMode, Server, ServerSettings};

fn sanitize_rdp_value(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

fn format_rdp_host_port(host: &str, port: u16, default_port: u16) -> String {
    let clean = sanitize_rdp_value(host);
    if port == 0 || port == default_port {
        return clean;
    }
    if clean.contains(':') && !clean.starts_with('[') {
        format!("[{clean}]:{port}")
    } else {
        format!("{clean}:{port}")
    }
}

/// 导出标准 `.rdp` 文件（严格遵守红线 #6：绝不含任何密码明文，防止 CRLF 指令注入）。
pub fn build_rdp_file_content(
    server: &Server,
    settings: &ServerSettings,
    username: Option<&str>,
    domain: Option<&str>,
    gateway_hostname: Option<&str>,
    gateway_port: Option<u16>,
) -> String {
    let mut lines = Vec::new();
    let full_addr = format_rdp_host_port(&server.host, server.port, 3389);
    lines.push(format!("full address:s:{full_addr}"));
    lines.push(format!("session bpp:i:{}", settings.color_depth));

    match settings.resolution_mode {
        ResolutionMode::FullScreen => {
            lines.push("screen mode id:i:2".to_string());
        }
        ResolutionMode::Fixed => {
            lines.push("screen mode id:i:1".to_string());
            lines.push(format!("desktopwidth:i:{}", settings.fixed_width));
            lines.push(format!("desktopheight:i:{}", settings.fixed_height));
        }
        ResolutionMode::FitWindow => {
            lines.push("screen mode id:i:1".to_string());
            lines.push("smart sizing:i:1".to_string());
        }
    }

    if (settings.smart_sizing || settings.resolution_mode == ResolutionMode::FitWindow)
        && !lines.iter().any(|l| l.starts_with("smart sizing:")) {
            lines.push("smart sizing:i:1".to_string());
        }

    if let Some(u) = username.map(sanitize_rdp_value).filter(|s| !s.is_empty()) {
        let formatted = match domain.map(sanitize_rdp_value).filter(|d| !d.is_empty()) {
            Some(d) => format!("{d}\\{u}"),
            None => u,
        };
        lines.push(format!("username:s:{formatted}"));
    }

    lines.push(format!("redirectclipboard:i:{}", i32::from(settings.redirect_clipboard)));
    lines.push(format!("drivestoredirect:s:{}", if settings.redirect_drives { "*" } else { "" }));
    lines.push(format!("redirectprinters:i:{}", i32::from(settings.redirect_printers)));
    lines.push(format!("redirectsmartcards:i:{}", i32::from(settings.redirect_smart_cards)));
    lines.push(format!("audiocapturemode:i:{}", i32::from(settings.redirect_microphone)));
    lines.push(format!("audiomode:i:{}", settings.audio as i32));
    lines.push(format!(
        "keyboardhook:i:{}",
        match settings.keyboard {
            KeyboardHookMode::OnLocal => 0,
            KeyboardHookMode::OnRemote => 1,
            KeyboardHookMode::OnFullScreen => 2,
        }
    ));
    if settings.connect_to_administer_server {
        lines.push("administrative session:i:1".to_string());
    }
    lines.push(format!("disable wallpaper:i:{}", i32::from(settings.disable_wallpaper)));
    lines.push(format!("disable full window drag:i:{}", i32::from(settings.disable_full_window_drag)));
    lines.push(format!("disable menu anims:i:{}", i32::from(settings.disable_menu_animations)));
    lines.push(format!("disable themes:i:{}", i32::from(settings.disable_themes)));
    lines.push(format!("allow font smoothing:i:{}", i32::from(!settings.disable_font_smoothing)));
    lines.push(format!("allow desktop composition:i:{}", i32::from(!settings.disable_desktop_composition)));
    lines.push("enablecredsspsupport:i:1".to_string());

    if let Some(gw) = gateway_hostname.map(sanitize_rdp_value).filter(|s| !s.is_empty()) {
        let gw_addr = format_rdp_host_port(&gw, gateway_port.unwrap_or(443), 443);
        lines.push(format!("gatewayhostname:s:{gw_addr}"));
        lines.push("gatewayusagemethod:i:1".to_string());
    }

    let _ = AudioRedirection::PlayOnThisComputer;
    lines.join("\r\n") + "\r\n"
}
