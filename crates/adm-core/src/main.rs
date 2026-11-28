use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() {
        println!("{}", adm_core::baseline_message());
        return ExitCode::SUCCESS;
    }
    let result = match args.as_slice() {
        [mode, path] if mode == "supervise" => adm_core::process::supervise(path.as_ref()),
        [mode, path] if mode == "serve" => adm_core::process::serve(path.as_ref()),
        _ => Err("usage: adm-core [supervise|serve DATABASE]".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("failed: {error}");
            ExitCode::FAILURE
        }
    }
}
