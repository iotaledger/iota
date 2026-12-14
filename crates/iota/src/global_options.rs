// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Command line options that apply to a whole command, readable anywhere
//! while the command runs without passing them through each function.

use std::{fmt::Display, future::Future};

/// Options given on the command line for the running command.
#[derive(Clone, Debug, Default)]
pub struct GlobalOptions {
    /// `-y` / `--yes`: accept the default answer instead of prompting.
    pub accept_defaults: bool,
    /// `--json`: print the result as JSON.
    pub json: bool,
}

tokio::task_local! {
    static GLOBAL_OPTIONS: GlobalOptions;
}

impl GlobalOptions {
    /// Run `future` with these options available through [`global_options`].
    ///
    /// The options are only visible in the task that polls `future`, not in
    /// tasks it spawns.
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        GLOBAL_OPTIONS.scope(self, future).await
    }
}

/// The options of the running command, or the defaults when called outside
/// [`GlobalOptions::scope`], such as from a test that runs a command directly.
pub fn global_options() -> GlobalOptions {
    GLOBAL_OPTIONS.try_with(Clone::clone).unwrap_or_default()
}

/// Print a message about what the command is doing, as opposed to its result:
/// to stdout, or to stderr with `--json` so that stdout holds only the JSON
/// result.
pub fn print_message(message: impl Display) {
    if global_options().json {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn options_are_visible_only_inside_the_scope() {
        assert!(!global_options().accept_defaults);
        let options = GlobalOptions {
            accept_defaults: true,
            json: false,
        };
        let inside = options
            .scope(async {
                tokio::task::yield_now().await;
                global_options().accept_defaults
            })
            .await;
        assert!(inside);
        assert!(!global_options().accept_defaults);
    }
}
