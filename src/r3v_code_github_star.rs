use crate::cli::args::SupportAction;

pub(crate) fn open_support(action: SupportAction) {
    let url = match action {
        SupportAction::Github => "https://github.com/R3vll/R3v-code",
    };

    if crate::r3v_code_base::auth::browser_suppressed(false) || open::that(url).is_err() {
        println!("{url}");
    }
}
