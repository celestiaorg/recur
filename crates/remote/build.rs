//! Generates, from the service traits in `recur-services`: the server's dispatch by method name,
//! the client's implementation of every trait, the runtime method table, and the recording
//! backend the round-trip tests drive. `build/table.rs` is the parsed method table a further
//! generator works from.

#[path = "build/generate.rs"]
mod generate;
#[path = "build/ids.rs"]
mod ids;
#[path = "build/table.rs"]
mod table;

use std::path::Path;

fn main() {
    let api = "../services/src/api";
    let own = [api, "methods.txt", "ids.txt", "build.rs", "build"];
    for input in own.iter().chain(ids::SOURCES) {
        println!("cargo::rerun-if-changed={input}");
    }
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let table = table::Table::load(Path::new(api), Path::new("methods.txt"));
    let ids = ids::Ids::load();
    for (file, tokens) in [
        ("dispatch.rs", generate::dispatch(&table)),
        ("client.rs", generate::client(&table)),
        ("methods.rs", generate::methods(&table)),
        ("probe.rs", generate::probe(&table)),
        ("router.rs", generate::router(&table, &ids)),
        ("ids.rs", ids.generate(&table)),
    ] {
        std::fs::write(Path::new(&out).join(file), tokens.to_string()).expect("write generated");
    }
}
