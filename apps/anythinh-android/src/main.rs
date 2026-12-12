#[cfg(not(target_os = "android"))]
fn main() -> eframe::Result {
    eframe::run_native(
        "Anythinh",
        eframe::NativeOptions::default(),
        Box::new(|cc| Ok(Box::new(anythinh_android::AnythinhApp::from_creation_context(cc)))),
    )
}

#[cfg(target_os = "android")]
fn main() {}
