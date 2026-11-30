use std::ops::Range;

use wesl::{
    CompileOptions,
    syntax::{GlobalDeclaration, Ident, TranslationUnit},
};

pub(crate) fn options() -> CompileOptions {
    CompileOptions {
        // Keep unused declarations so Naga can inspect the whole author's interface.
        strip: false,
        // Material hooks reference stock declarations supplied after translation.
        validate: false,
        ..CompileOptions::default()
    }
}

// WESL's module walk can visit imports in different orders. WGSL global declarations are
// order-independent. Sort their serialized forms to stabilize the artifacts and pipeline keys.
pub(crate) fn emit(
    unit: &TranslationUnit,
    mut declaration: impl FnMut(Option<&Ident>, usize, Range<usize>),
) -> String {
    let mut directives: Vec<_> = unit
        .global_directives
        .iter()
        .map(ToString::to_string)
        .collect();
    directives.sort_unstable();
    directives.dedup();
    let mut wgsl = String::new();
    for directive in directives {
        wgsl.push_str(&directive);
        wgsl.push('\n');
    }

    let mut declarations: Vec<_> = unit
        .global_declarations
        .iter()
        .filter_map(|node| {
            let ident = match node.node() {
                GlobalDeclaration::Void => return None,
                GlobalDeclaration::ConstAssert(_) => None,
                GlobalDeclaration::Declaration(value) => Some(&value.ident),
                GlobalDeclaration::TypeAlias(value) => Some(&value.ident),
                GlobalDeclaration::Struct(value) => Some(&value.ident),
                GlobalDeclaration::Function(value) => Some(&value.ident),
            };
            Some((node.to_string(), ident, node.span().start))
        })
        .collect();
    declarations.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    for (text, ident, original_offset) in declarations {
        let start = wgsl.len();
        wgsl.push_str(&text);
        declaration(ident, original_offset, start..wgsl.len());
        wgsl.push_str("\n\n");
    }
    wgsl
}
