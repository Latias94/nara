use super::*;

#[derive(Component)]
struct Material([f32; 4]);

impl FullscreenMaterial for Material {
    const STAGE: PostProcessStage = PostProcessStage::AfterBloom;
    type Uniform = [f32; 4];

    fn shader(&self) -> FullscreenShader {
        FullscreenShader::Wgsl(SHADER)
    }

    fn uniform(&self) -> Self::Uniform {
        self.0
    }
}

const SHADER: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    struct Tint { color: vec4f };
    @group(0) @binding(2) var<uniform> tint: Tint;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        return textureLoad(source, vec2i(pixel.xy), 0) * tint.color;
    }
";

#[test]
fn registration_uses_the_same_pass_and_stage_in_app_and_registry() {
    let mut app = App::new();
    app.register_fullscreen_material::<Material>().unwrap();
    let mut registry = RenderPassRegistry::default();
    registry.register_fullscreen_material::<Material>().unwrap();
    let expected = [(PassId(type_name::<Material>()), Material::STAGE)];
    for registry in [app.world().non_send::<RenderPassRegistry>(), &registry] {
        assert!(
            registry
                .post_processes()
                .map(|(_, id, stage, _)| (id, stage))
                .eq(expected)
        );
    }
    assert!(
        matches!(registry.register_fullscreen_material::<Material>(), Err(GraphError::DuplicatePass(id)) if id == expected[0].0)
    );
    assert!(app.register_fullscreen_material::<Material>().is_err());
}

#[test]
fn typed_uniform_size_matches_the_reflected_binding() {
    let shader = PostProcessShaderAsset::from_wgsl(SHADER).unwrap();
    let mut contract = UniformContract {
        size: size_of::<[f32; 4]>(),
        layout: None,
    };
    assert!(contract.matches(shader.parameter_layout()));
    contract.size /= 2;
    assert!(!contract.matches(shader.parameter_layout()));
    contract.size = 0;
    assert!(!contract.matches(shader.parameter_layout()));
    assert!(contract.matches(None));
}
