//! Validate a real SDK directory from the command line.
//!
//! ```sh
//! cargo run -p volucer-php-sdk --example inspect -- C:\php-8.5.13-zts
//! ```

use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(root) = std::env::args().nth(1) else {
        eprintln!("usage: inspect <php-sdk-dir>");
        return ExitCode::from(2);
    };
    let root = std::path::Path::new(&root);
    match volucer_php_sdk::inspect(root) {
        Ok(sdk) => {
            println!("root            {}", sdk.root.display());
            println!("layout          {:?}", sdk.layout);
            println!("include dir     {}", sdk.include_dir.display());
            println!("embed library   {}", sdk.embed_lib.display());
            println!(
                "engine import   {}",
                sdk.engine_import_lib
                    .as_ref()
                    .map_or_else(|| "-".to_string(), |p| p.display().to_string())
            );
            println!(
                "engine dll      {}",
                sdk.engine_dll
                    .as_ref()
                    .map_or_else(|| "-".to_string(), |p| p.display().to_string())
            );
            println!("header version  {}", sdk.header_version);
            println!(
                "engine version  {}",
                sdk.engine_version.as_deref().unwrap_or("- (not readable)")
            );
            println!("thread safety   {:?}", sdk.thread_safety);
            println!("shared engine   {}", sdk.links_shared_engine());
            println!("defines         {}", sdk.defines().join(" "));
            println!(
                "includes        {}",
                sdk.include_dirs()
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(";")
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("invalid SDK: {error}");
            ExitCode::FAILURE
        }
    }
}
