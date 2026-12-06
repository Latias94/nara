use std::ops::Range;

use wesl::{
    pass::Visit,
    syntax::{GlobalDeclaration, Ident, StatementNode, TranslationUnit},
};

pub(crate) fn declaration_ident(declaration: &GlobalDeclaration) -> Option<&Ident> {
    match declaration {
        GlobalDeclaration::Declaration(value) => Some(&value.ident),
        GlobalDeclaration::TypeAlias(value) => Some(&value.ident),
        GlobalDeclaration::Struct(value) => Some(&value.ident),
        GlobalDeclaration::Function(value) => Some(&value.ident),
        GlobalDeclaration::Void
        | GlobalDeclaration::ConstAssert(_)
        | GlobalDeclaration::Compound(_) => None,
    }
}

pub(crate) fn visit_statements(
    declaration: &GlobalDeclaration,
    mut visit: impl FnMut(&StatementNode),
) {
    fn walk(node: &StatementNode, visit: &mut impl FnMut(&StatementNode)) {
        visit(node);
        for child in Visit::<StatementNode>::visit(node.node()) {
            walk(child, visit);
        }
    }

    for statement in Visit::<StatementNode>::visit(declaration) {
        walk(statement, &mut visit);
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
        .filter(|node| !node.is_void())
        .map(|node| (node.to_string(), declaration_ident(node), node.span().start))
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
