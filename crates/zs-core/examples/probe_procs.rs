use std::time::Duration;
fn main() {
    let args = ["/FI", "IMAGENAME eq ZCode.exe", "/NH", "/FO", "CSV"];
    match zs_core::procutil::run_capture("tasklist", &args, Duration::from_secs(5)) {
        Some(out) => {
            println!("raw len={} lines={}", out.len(), out.lines().count());
            for l in out.lines().take(3) { println!("  [{l}]"); }
            println!("parsed pids={:?}", zs_core::procutil::parse_tasklist_pids(&out));
        }
        None => println!("run_capture returned None"),
    }
    println!("is_zcode_running={}", zs_core::switcher::default_backend().is_zcode_running());
}
