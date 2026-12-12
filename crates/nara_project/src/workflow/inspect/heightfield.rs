use nara_asset::Heightfield3dAsset;
use nara_cook::source::import_heightfield;

use super::{
    AssetInspection, Diagnostic, HeightfieldInspection, IndexedAsset, InspectError, Inspection,
    ProductInspection,
};

pub(super) fn inspect(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    report: &mut AssetInspection,
) -> Result<(), InspectError> {
    let bundle = import_heightfield(&index.source(), index.asset_root(), asset)?;
    let primary = bundle.primary();
    let field = Heightfield3dAsset::from_cooked(&primary.bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            "nara.import.decode_heightfield",
            "import",
            error.to_string(),
        ))
    })?;
    let (min, max) = field.height_range();
    report.heightfield = Some(HeightfieldInspection {
        rows: field.rows(),
        columns: field.columns(),
        size: field.size().to_array(),
        height_scale: field.height_scale(),
        height_range: [min, max],
    });
    report.products.push(ProductInspection {
        reference: primary.reference,
        kind: primary.kind,
        byte_size: primary.bytes.len(),
        dependencies: primary.dependencies.clone(),
    });
    Ok(())
}
