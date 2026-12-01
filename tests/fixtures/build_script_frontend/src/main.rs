//! Reports which frontend the production build script selected.
fn main() {
    let index = include_str!(concat!(env!("ASTER_FRONTEND_DIST_DIR"), "/index.html"));
    println!(
        "{}",
        if index.contains("Frontend Not Built") {
            "fallback"
        } else {
            "real"
        }
    );
}
