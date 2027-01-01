use super::*;

pub(super) fn parse_component_args(attributes: &[Attribute]) -> Result<ComponentArgs> {
    let mut args = ComponentArgs::default();
    let mut field_capabilities = None;
    for attribute in attributes
        .iter()
        .filter(|attribute| attribute.path().is_ident("schema"))
    {
        attribute.parse_nested_meta(|meta| {
            if meta.path.is_ident("id") {
                set_once(&mut args.id, meta.value()?.parse()?, meta.path.span(), "id")
            } else if meta.path.is_ident("version") {
                set_once(
                    &mut args.version,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "version",
                )
            } else if meta.path.is_ident("alias") {
                args.aliases.push(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("validate") {
                set_once(
                    &mut args.validator,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "validate",
                )
            } else if meta.path.is_ident("group") {
                set_once(
                    &mut args.group,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "group",
                )
            } else if meta.path.is_ident("transparent") {
                let span = meta.path.span();
                set_once(&mut args.transparent, span, span, "transparent")
            } else if meta.path.is_ident("bitmask") {
                let span = meta.path.span();
                set_once(
                    &mut args.bitmask,
                    values::Bitmask::parse(meta)?,
                    span,
                    "bitmask",
                )
            } else if meta.path.is_ident("attr") {
                args.attributes.parse(&meta)
            } else if meta.path.is_ident("default") {
                let span = meta.path.span();
                set_once(&mut args.use_default, span, span, "default")
            } else if meta.path.is_ident("component_capabilities") {
                let span = meta.path.span();
                let capabilities = parse_capabilities(meta)?;
                validate_component_capabilities(&capabilities, span)?;
                set_once(
                    &mut args.component_capabilities,
                    capabilities,
                    span,
                    "component_capabilities",
                )
            } else if meta.path.is_ident("field_capabilities") {
                let span = meta.path.span();
                let capabilities = parse_capabilities(meta)?;
                set_once(
                    &mut field_capabilities,
                    (capabilities, span),
                    span,
                    "field_capabilities",
                )
            } else if meta.path.is_ident("tombstone") {
                args.tombstones.push(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("crate") {
                let literal: LitStr = meta.value()?.parse()?;
                let path = literal.parse_with(Path::parse_mod_style)?;
                set_once(&mut args.crate_path, path, meta.path.span(), "crate")
            } else if meta.path.is_ident("authoring_initial") {
                set_once(
                    &mut args.authoring_initial,
                    meta.path.span(),
                    meta.path.span(),
                    "authoring_initial",
                )
            } else {
                Err(meta.error("unsupported Schema attribute"))
            }
        })?;
    }
    if let Some((field, span)) = field_capabilities {
        validate_field_subset(
            &field,
            args.component_capabilities
                .as_deref()
                .unwrap_or(Capability::DEFAULT),
            span,
        )?;
        args.field_capabilities = Some(field);
    }
    Ok(args)
}

pub(super) fn component_identity(
    id: Option<LitStr>,
    version: Option<LitInt>,
    span: Span,
) -> Result<(LitStr, u32)> {
    let id = require(id, span, "missing component `id`")?;
    let version = require(version, span, "missing component `version`")?;
    let value = version.base10_parse::<u32>()?;
    if value == 0 {
        return Err(Error::new(
            version.span(),
            "component version must be non-zero",
        ));
    }
    Ok((id, value))
}

pub(super) fn reject_cfg_attrs(attrs: &[Attribute]) -> Result<()> {
    if let Some(attribute) = attrs
        .iter()
        .find(|attribute| attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr"))
    {
        return Err(Error::new_spanned(
            attribute,
            "configuration-dependent persistent fields are not supported",
        ));
    }
    Ok(())
}

pub(super) fn parse_field(
    field: Field,
    tuple_payload: bool,
    component_capabilities: Option<(&[Capability], &[Capability])>,
) -> Result<PersistentField> {
    reject_cfg_attrs(&field.attrs)?;
    let ident = field
        .ident
        .ok_or_else(|| Error::new_spanned(&field.ty, "persistent field must be named"))?;
    let mut args = FieldArgs::default();
    for attribute in field
        .attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("schema"))
    {
        attribute.parse_nested_meta(|meta| {
            if tuple_payload && (meta.path.is_ident("default") || meta.path.is_ident("id")) {
                return Err(Error::new_spanned(
                    &meta.path,
                    "a tuple payload cannot declare default or id",
                ));
            }
            if component_capabilities.is_none()
                && [
                    "alias",
                    "capabilities",
                    "initial",
                    "read_only",
                    "color_srgb",
                    "step",
                    "unit",
                    "tooltip",
                    "attr",
                ]
                .iter()
                .any(|name| meta.path.is_ident(name))
            {
                return Err(meta.error("attribute is only supported on component fields"));
            }
            if meta.path.is_ident("id") {
                set_once(&mut args.id, meta.value()?.parse()?, meta.path.span(), "id")
            } else if meta.path.is_ident("alias") {
                args.aliases.push(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("capabilities") {
                let span = meta.path.span();
                let capabilities = parse_capabilities(meta)?;
                validate_field_subset(
                    &capabilities,
                    component_capabilities.unwrap_or_default().1,
                    span,
                )?;
                set_once(&mut args.capabilities, capabilities, span, "capabilities")
            } else if meta.path.is_ident("initial") {
                set_once(
                    &mut args.initial,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "initial",
                )
            } else if meta.path.is_ident("range") {
                let span = meta.path.span();
                let range = parse_numeric_range(meta)?;
                set_once(&mut args.range, range, span, "range")
            } else if meta.path.is_ident("asset_demand") {
                let ident: Ident = meta.value()?.parse()?;
                let demand = AssetDemand::parse(&ident)?;
                set_once(
                    &mut args.asset_demand,
                    (demand, ident.span()),
                    meta.path.span(),
                    "asset_demand",
                )
            } else if args.metadata.parse(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unsupported persistent field attribute"))
            }
        })?;
    }
    if let Some(span) = args.metadata.skip
        && (args.id.is_some()
            || !args.aliases.is_empty()
            || args.capabilities.is_some()
            || args.initial.is_some()
            || args.range.is_some()
            || args.asset_demand.is_some()
            || args.metadata.has_editor_metadata())
    {
        return Err(Error::new(
            span,
            "skip cannot be combined with authored field metadata",
        ));
    }
    let id = args
        .id
        .unwrap_or_else(|| LitStr::new(&ident.unraw().to_string(), ident.span()));
    if args.aliases.is_empty() {
        args.aliases.push(id.clone());
    }
    let (default_capabilities, _) = component_capabilities.unwrap_or_default();
    let mut capabilities = args
        .capabilities
        .unwrap_or_else(|| default_capabilities.to_vec());
    if args.metadata.read_only.is_some() {
        capabilities.retain(|capability| *capability != Capability::Edit);
    }
    if let Some(initial) = &args.initial {
        validate_initial_literal(initial)?;
    }
    Ok(PersistentField {
        ident,
        ty: field.ty,
        id,
        aliases: args.aliases,
        capabilities,
        initial: args.initial,
        range: args.range,
        asset_demand: args.asset_demand,
        metadata: args.metadata,
    })
}

fn parse_numeric_range(meta: syn::meta::ParseNestedMeta<'_>) -> Result<NumericRange> {
    if meta.input.peek(Token![=]) {
        let range: ExprRange = meta.value()?.parse()?;
        let inclusive = matches!(range.limits, syn::RangeLimits::Closed(_));
        let min = range
            .start
            .map(|value| numeric_literal(*value).map(|value| (true, value)))
            .transpose()?;
        let max = range
            .end
            .map(|value| numeric_literal(*value).map(|value| (inclusive, value)))
            .transpose()?;
        if min.is_none() && max.is_none() {
            return Err(meta.error("range requires at least one bound"));
        }
        return Ok(NumericRange { min, max });
    }
    let mut range = NumericRange::default();
    meta.parse_nested_meta(|bound| {
        let (side, inclusive) = if bound.path.is_ident("min_inclusive") {
            (&mut range.min, true)
        } else if bound.path.is_ident("min_exclusive") {
            (&mut range.min, false)
        } else if bound.path.is_ident("max_inclusive") {
            (&mut range.max, true)
        } else if bound.path.is_ident("max_exclusive") {
            (&mut range.max, false)
        } else {
            return Err(bound
                .error("expected min_inclusive, min_exclusive, max_inclusive or max_exclusive"));
        };
        if side.is_some() {
            return Err(bound.error("a range may declare each endpoint only once"));
        }
        let value = numeric_literal(bound.value()?.parse()?)?;
        *side = Some((inclusive, value));
        Ok(())
    })?;
    if range.min.is_none() && range.max.is_none() {
        return Err(meta.error("range requires at least one bound"));
    }
    Ok(range)
}

fn numeric_literal(value: Expr) -> Result<Expr> {
    if matches!(
        initial_scalar_literal(&value),
        Ok(Lit::Int(_) | Lit::Float(_))
    ) {
        Ok(value)
    } else {
        Err(Error::new_spanned(
            value,
            "range bounds must be numeric literals or negative numeric literals",
        ))
    }
}

pub(super) fn initial_scalar_literal(initial: &Expr) -> Result<&Lit> {
    let literal = match initial {
        Expr::Lit(literal) => &literal.lit,
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => match unary.expr.as_ref() {
            Expr::Lit(literal) if matches!(literal.lit, Lit::Int(_) | Lit::Float(_)) => {
                &literal.lit
            }
            _ => {
                return Err(Error::new_spanned(
                    initial,
                    "initial must be a scalar literal or negative numeric literal",
                ));
            }
        },
        _ => {
            return Err(Error::new_spanned(
                initial,
                "initial must be a scalar literal or negative numeric literal",
            ));
        }
    };
    Ok(literal)
}

fn validate_initial_literal(initial: &Expr) -> Result<()> {
    let literal = initial_scalar_literal(initial)?;
    match literal {
        Lit::Bool(_) | Lit::Str(_) | Lit::Int(_) | Lit::Float(_) => Ok(()),
        _ => Err(Error::new_spanned(
            initial,
            "initial must be a scalar literal or negative numeric literal",
        )),
    }
}

pub(super) fn is_float_literal(literal: &Lit) -> bool {
    match literal {
        Lit::Float(_) => true,
        // Rust permits integer-shaped float literals; syn preserves their lexical shape.
        Lit::Int(literal) => matches!(literal.suffix(), "f32" | "f64"),
        _ => false,
    }
}

fn parse_capabilities(meta: syn::meta::ParseNestedMeta<'_>) -> Result<Vec<Capability>> {
    let mut capabilities = BTreeSet::new();
    meta.parse_nested_meta(|nested| {
        let Some(ident) = nested.path.get_ident() else {
            return Err(nested.error("capability must be a single identifier"));
        };
        let capability = Capability::parse(ident)?;
        if !capabilities.insert(capability) {
            return Err(nested.error("duplicate component capability"));
        }
        Ok(())
    })?;
    Ok(capabilities.into_iter().collect())
}

fn validate_component_capabilities(capabilities: &[Capability], span: Span) -> Result<()> {
    if capabilities
        .iter()
        .any(|capability| !capability.is_component_capability())
    {
        return Err(Error::new(
            span,
            "asset_ref and entity_ref are field-only capabilities",
        ));
    }
    Ok(())
}

fn validate_field_subset(field: &[Capability], component: &[Capability], span: Span) -> Result<()> {
    if let Some(capability) = field
        .iter()
        .find(|capability| capability.is_component_capability() && !component.contains(capability))
    {
        return Err(Error::new(
            span,
            format!("field capability {capability:?} exceeds component capability"),
        ));
    }
    Ok(())
}
