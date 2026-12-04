// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{fs::File, io::Write};

use clap::{Parser, ValueEnum};

use crate::json_rpc_spec::{FILE_PATH, assert_matches_recorded_spec, spec_json};

mod examples;
mod json_rpc_spec;

#[derive(Debug, Parser, Clone, Copy, ValueEnum)]
enum Action {
    Print,
    Test,
    Record,
}

#[derive(Debug, Parser)]
#[command(
    name = "IOTA format generator",
    about = "Trace serde (de)serialization to generate format descriptions for IOTA types"
)]
struct Options {
    #[arg(value_enum, default_value = "Record", ignore_case = true)]
    action: Action,
}

#[tokio::main]
async fn main() {
    let options = Options::parse();
    let content = spec_json();

    match options.action {
        Action::Print => println!("{content}"),
        Action::Record => {
            let mut f = File::create(FILE_PATH).unwrap();
            writeln!(f, "{content}").unwrap();
        }
        Action::Test => assert_matches_recorded_spec(&content),
    }
}
