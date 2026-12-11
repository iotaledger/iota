// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! This crate sets `autotests = false`, so a file in `tests/` is compiled and
//! run only if one of the `[[test]]` targets in `Cargo.toml` declares it as a
//! module.

use std::{collections::BTreeMap, fs, path::Path};

#[test]
fn every_test_file_is_a_module_of_one_test_target() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tests_dir = crate_dir.join("tests");
    let manifest = fs::read_to_string(crate_dir.join("Cargo.toml"))
        .expect("the crate's Cargo.toml is readable");
    // The `path` of every `[[test]]` target, relative to `tests/`.
    let targets: Vec<String> = manifest
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("path = \"tests/")?
                .strip_suffix('"')
                .map(str::to_owned)
        })
        .collect();

    let mut declared_in: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for target in targets.iter().filter(|target| !target.contains('/')) {
        let source = fs::read_to_string(tests_dir.join(target))
            .expect("every [[test]] path in Cargo.toml is a readable file");
        for line in source.lines() {
            if let Some(module) = line
                .strip_prefix("mod ")
                .and_then(|rest| rest.strip_suffix(';'))
            {
                declared_in
                    .entry(module.to_owned())
                    .or_default()
                    .push(target);
            }
        }
    }

    let mut problems = Vec::new();
    for entry in fs::read_dir(&tests_dir).expect("the tests/ directory is readable") {
        let path = entry
            .expect("the tests/ directory entries are readable")
            .path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("the tests/ file names are UTF-8");
        if path.is_dir() {
            let main = format!("{name}/main.rs");
            if path.join("main.rs").exists() && !targets.contains(&main) {
                problems.push(format!(
                    "tests/{main} is not a [[test]] target in Cargo.toml"
                ));
            }
            continue;
        }
        let Some(module) = name.strip_suffix(".rs") else {
            continue;
        };
        if targets.iter().any(|target| target == name) {
            continue;
        }
        match declared_in.get(module).map(Vec::as_slice) {
            Some([_]) => {}
            Some(targets) => problems.push(format!(
                "tests/{name} is declared as a module in more than one test target: {targets:?}"
            )),
            None => problems.push(format!(
                "tests/{name} is not part of any test target: add `mod {module};` to one of the \
                 [[test]] files in Cargo.toml"
            )),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
