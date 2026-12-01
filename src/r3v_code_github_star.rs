use crate::cli::args::SupportAction;

pub(crate) fn open_support(action: SupportAction) {
    let url = match action {
        SupportAction::Github => "https://github.com/dragonked2/r3v_code",
        SupportAction::Donate => "https://buymeacoffee.com/dragonked2",
    };

    if crate::r3v_code_base::auth::browser_suppressed(false) || open::that(url).is_err() {
        println!("{url}");
    }
}
