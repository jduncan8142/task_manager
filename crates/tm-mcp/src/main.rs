// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm-mcp` on standard input and output, or over HTTP.

use std::process::ExitCode;

use rmcp::transport::io::stdio_pipes;
use tm_client::clock::Clock;
use tm_client::hosts::Host;
use tm_client::rules::{Settings, config_dir};
use tm_client::session::Ways;
use tm_mcp::args::{self, Command, Http};
use tm_mcp::http::{self, Token};
use tm_mcp::{Reachable, Setup, say};
use tm_schema::text::printable;

/// The exit status if what it was given is not fit to start with. The
/// shipped unit does not start it again for that.
const REFUSED: u8 = 3;

fn main() -> ExitCode {
    let (hosts, http) = match args::parse(lexopt::Parser::from_env()) {
        Ok(Command::Help) => {
            print!("{}", args::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("tm-mcp {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Command::Serve(hosts, http)) => (hosts, http),
        Err(error) => {
            eprintln!("tm-mcp: {}\n", printable(&error.to_string()));
            eprint!("{}", args::USAGE);
            return ExitCode::from(2);
        }
    };
    let ready = setup(hosts, http.is_some()).and_then(|setup| {
        let http = http.map(|http| Ok::<_, String>((token(&http)?, http)));
        Ok((setup, http.transpose()?))
    });
    let (setup, http) = match ready {
        Ok(ready) => ready,
        Err(error) => {
            say(&error);
            return ExitCode::from(REFUSED);
        }
    };
    let served = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
        .and_then(|runtime| {
            let served = runtime.block_on(async {
                match http {
                    Some((token, http)) => over_http(setup, token, http).await,
                    None => {
                        let (input, output) = stdio_pipes();
                        tm_mcp::serve(setup, input, output).await
                    }
                }
            });
            // The client is gone: no host is waited for any longer.
            runtime.shutdown_background();
            served
        });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(&error);
            ExitCode::FAILURE
        }
    }
}

/// What there is for this user, to serve `hosts` or, if none was named,
/// those of tm's list.
fn setup(hosts: Vec<Host>, over_http: bool) -> Result<Setup, String> {
    let env = |name: &str| std::env::var_os(name);
    let list = tm_client::hosts::list_path(env);
    let hosts = if hosts.is_empty() {
        Reachable::Listed(list)
    } else {
        Reachable::only(hosts, list.as_deref()).map_err(|error| error.to_string())?
    };
    let path = Settings::path(env);
    let settings = Settings::read(path.as_deref());
    let settings = settings.map_err(|error| error.to_string())?;
    let masking = match over_http {
        true => settings.mcp_http(),
        false => settings.mcp(),
    };
    if over_http {
        // A service may have another idea of where this is than a shell.
        match path.filter(|path| path.exists()) {
            Some(path) => say(&format!("masking as {} says", path.display())),
            None => say("masking by the built-in rules: there is no file redact"),
        }
    }
    if over_http && masking.is_plain() {
        say("secrets in command lines are not masked: `output mcp-http plain` is set");
    }
    Ok(Setup {
        ways: Ways::find(env),
        hosts,
        masking,
        clock: Clock::local(),
    })
}

fn token(http: &Http) -> Result<Token, String> {
    let usual = || Some(config_dir(|name| std::env::var_os(name))?.join("mcp-token"));
    match http.token_file.clone().or_else(usual) {
        Some(path) => Token::read(&path),
        None => Err("there is no home directory to find the token in: give --token-file".into()),
    }
}

async fn over_http(setup: Setup, token: Token, http: Http) -> Result<(), String> {
    let port = http.port;
    let listener = http::listen(port)
        .await
        .map_err(|error| format!("127.0.0.1:{port}: {error}"))?;
    let at = listener.local_addr().map_err(|error| error.to_string())?;
    say(&format!("serving http://{at}{}", http::PATH));
    http::serve(setup, listener, token, http.names).await;
    Ok(())
}
