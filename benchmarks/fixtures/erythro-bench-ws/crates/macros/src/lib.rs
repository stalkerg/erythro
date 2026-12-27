use proc_macro::{TokenStream, TokenTree};

/// Generate a label for a unit struct, the only shape used by the fixture.
#[proc_macro_derive(Label)]
pub fn derive_label(input: TokenStream) -> TokenStream {
    let mut tokens = input
        .into_iter()
        .skip_while(|t| !matches!(t, TokenTree::Ident(id) if id.to_string() == "struct"))
        .skip(1);
    match (tokens.next(), tokens.next()) {
        (Some(TokenTree::Ident(name)), Some(TokenTree::Punct(end))) if end.as_char() == ';' => {
            format!(
                "impl {name} {{ pub const fn label() -> &'static str {{ stringify!({name}) }} }}"
            )
            .parse()
            .unwrap()
        }
        _ => "compile_error!(\"Label expects a unit struct\");"
            .parse()
            .unwrap(),
    }
}
