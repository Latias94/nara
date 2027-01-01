use quote::quote;

pub(crate) mod bundle;
pub(crate) mod event;
pub(crate) mod system_param;

// Nest wide derives within the tuple arity implemented by each Bevy trait.
fn ordered_tuple<const LIMIT: usize>(
    mut fields: Vec<proc_macro2::TokenStream>,
) -> proc_macro2::TokenStream {
    while fields.len() > LIMIT {
        fields = fields
            .chunks(LIMIT)
            .map(|chunk| quote!((#(#chunk,)*)))
            .collect();
    }
    quote!((#(#fields,)*))
}
