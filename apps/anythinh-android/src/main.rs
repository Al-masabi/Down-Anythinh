#[cfg(not(target_os = "android"))]
fn main() -> eframe::Result {
    eframe::run_native(
        "Anythinh",
        eframe::NativeOptions::default(),
        Box::new(|_| Ok(Box::new(anythinh_android::AnythinhApp::new()))),
    )
}

#[cfg(target_os = "android")]
fn main() {}
