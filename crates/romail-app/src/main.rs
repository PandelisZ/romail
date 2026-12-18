//! Romail entry point. Everything interesting lives in the library crate so
//! it can be exercised by `#[gpui::test]`s.

fn main() {
    let options = match romail_app::app::LaunchOptions::from_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("romail: {message}\n\n{}", romail_app::app::USAGE);
            std::process::exit(2);
        }
    };
    if options.help {
        println!("{}", romail_app::app::USAGE);
        return;
    }
    romail_app::app::run(options);
}
