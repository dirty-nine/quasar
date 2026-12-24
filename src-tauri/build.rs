use std::path::Path;

fn main() {
    // The UI (Task 13) builds `../ui/dist`. Until it exists, a placeholder
    // page keeps `tauri::generate_context!` (which embeds that folder)
    // compiling. An existing index.html is never touched.
    let dist = Path::new("../ui/dist");
    if !dist.join("index.html").exists() {
        std::fs::create_dir_all(dist).expect("create ../ui/dist");
        std::fs::write(
            dist.join("index.html"),
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>quasar</title></head>\
             <body><p>The quasar UI has not been built yet (run node ui/build.js).</p></body></html>\n",
        )
        .expect("write placeholder ui/dist/index.html");
    }
    println!("cargo:rerun-if-changed=../ui/dist/index.html");
    tauri_build::build()
}
