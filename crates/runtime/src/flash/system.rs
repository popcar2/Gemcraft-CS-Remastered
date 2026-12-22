//! Operating-system services: opening links in the browser.

/// Open a web link in the system browser (only http/https links).
pub fn open_url(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        eprintln!("[runtime] not opening link {url}: only web links are allowed");
        return;
    }
    let r = if cfg!(windows) {
        std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    match r {
        // (waited for, so that it does not stay behind as a zombie)
        Ok(mut c) => drop(std::thread::Builder::new().name("open-url".into()).spawn(move || c.wait())),
        Err(e) => eprintln!("[runtime] could not open {url}: {e}"),
    }
}
