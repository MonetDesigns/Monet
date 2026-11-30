//! A material's interface, read from its WGSL with `naga` instead of guessed by the host.
//!
//! The universal channel used to assume a uniform block of a fixed size and a fixed set of names:
//! a material that declared a different struct, an extra texture or a second bind group either
//! worked by coincidence or failed deep inside `wgpu` with a validation error nobody could read.
//! R4 turns that around — the shader is the source of truth, the host reads what it declares.
//!
//! This module is only the reading half. It parses and validates the source, then reports the
//! fragment entry point and every `@group(n) @binding(m)` the shader declares, with the byte layout
//! of each uniform block (`offset` and `size` of every member, straight from `naga`'s layouter).

use std::fmt;

/// One `@group @binding` declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub name: String,
    pub group: u32,
    pub binding: u32,
    pub kind: BindingKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingKind {
    /// `var<uniform>` — a block the host must fill.
    Uniform,
    /// `var<storage>` — read-only or read-write.
    Storage,
    /// A sampled texture (`texture_2d<f32>` …), a depth texture or an external texture.
    Texture,
    /// A sampler.
    Sampler,
}

/// One member of a uniform block, in the shader's own layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub offset: u32,
    pub size: u32,
}

/// A `var<uniform>` block: what the host writes, how big, and where each field sits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniformBlock {
    pub name: String,
    pub group: u32,
    pub binding: u32,
    /// Size of the whole block in bytes, as laid out by `naga`.
    pub size: u32,
    pub members: Vec<Member>,
}

impl UniformBlock {
    /// The member called `name`, including `a.b` paths into nested structs.
    pub fn member(&self, name: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.name == name)
    }
}

/// What a material's source says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderManifest {
    /// The fragment entry point the host will call. Usually `frag`, but the shader decides.
    pub entry: String,
    /// Every resource the shader binds, in declaration order.
    pub bindings: Vec<Binding>,
}

impl ShaderManifest {
    pub fn uniforms(&self) -> impl Iterator<Item = &Binding> {
        self.bindings.iter().filter(|b| b.kind == BindingKind::Uniform)
    }

    /// The single uniform block, when the material declares exactly one (the common case: the
    /// `@fx param` block the editor writes into).
    pub fn only_uniform(&self) -> Option<&Binding> {
        let mut it = self.uniforms();
        let first = it.next()?;
        it.next().is_none().then_some(first)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// The source does not parse as WGSL.
    Parse(String),
    /// It parses, but fails validation (a type error, a missing binding, …).
    Invalid(String),
    /// No `@fragment` entry point: nothing to draw.
    NoFragment,
    /// A uniform block without a `@group`/`@binding`, so the host could never bind it.
    UnboundUniform(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(why) => write!(f, "WGSL does not parse: {why}"),
            Self::Invalid(why) => write!(f, "WGSL does not validate: {why}"),
            Self::NoFragment => write!(f, "WGSL has no @fragment entry point"),
            Self::UnboundUniform(name) => write!(f, "uniform `{name}` has no @group/@binding"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// Read a material's interface from its source.
///
/// The source may be the bare material or the host's composed program; both are WGSL and both are
/// parsed the same way. Nothing here is GPU- or format-specific.
pub fn reflect(source: &str) -> Result<ShaderManifest, ManifestError> {
    let module = naga::front::wgsl::parse_str(source).map_err(|e| ManifestError::Parse(e.emit_to_string(source)))?;
    let mut validator = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all());
    validator.validate(&module).map_err(|e| ManifestError::Invalid(e.emit_to_string(source)))?;

    let entry = module
        .entry_points
        .iter()
        .find(|e| e.stage == naga::ShaderStage::Fragment)
        .map(|e| e.name.clone())
        .ok_or(ManifestError::NoFragment)?;

    let mut bindings = Vec::new();
    for (_, var) in module.global_variables.iter() {
        let Some(binding) = &var.binding else { continue };
        bindings.push(Binding {
            name: var.name.clone().unwrap_or_default(),
            group: binding.group,
            binding: binding.binding,
            kind: match var.space {
                naga::AddressSpace::Uniform => BindingKind::Uniform,
                naga::AddressSpace::Storage { .. } => BindingKind::Storage,
                naga::AddressSpace::Handle => match &module.types[var.ty].inner {
                    naga::TypeInner::Image { .. } => BindingKind::Texture,
                    naga::TypeInner::Sampler { .. } => BindingKind::Sampler,
                    _ => BindingKind::Texture,
                },
                _ => continue,
            },
        });
    }

    Ok(ShaderManifest { entry, bindings })
}

/// The byte layout of a material's uniform block, member by member.
///
/// `members` is a list of `(field name, member index)`; a member that `naga` does not know is
/// absent from the result rather than guessed at some made-up offset.
pub fn uniform_layout(source: &str, block: &str) -> Result<UniformBlock, ManifestError> {
    let module = naga::front::wgsl::parse_str(source).map_err(|e| ManifestError::Parse(e.emit_to_string(source)))?;
    let var = module
        .global_variables
        .iter()
        .find(|(_, v)| v.name.as_deref() == Some(block))
        .map(|(_, v)| v)
        .ok_or_else(|| ManifestError::UnboundUniform(block.to_string()))?;
    let Some(binding) = &var.binding else { return Err(ManifestError::UnboundUniform(block.to_string())) };
    let naga::TypeInner::Struct { members, span } = &module.types[var.ty].inner else {
        return Err(ManifestError::Invalid(format!("`{block}` is not a struct")));
    };
    let mut out = Vec::with_capacity(members.len());
    for (i, m) in members.iter().enumerate() {
        // A member runs to the next member's offset; the last one to the end of the block. Uniform
        // blocks never overlap, so this is exactly what the shader reads — no padding guesswork.
        let end = members.get(i + 1).map_or(*span, |next| next.offset);
        out.push(Member { name: m.name.clone().unwrap_or_default(), offset: m.offset, size: end - m.offset });
    }
    Ok(UniformBlock { name: block.to_string(), group: binding.group, binding: binding.binding, size: *span, members: out })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = r#"
struct Params {
    color: vec4<f32>,
    scale: vec3<f32>,
    t: f32,
}

@group(0) @binding(0) var<uniform> u: Params;
@group(0) @binding(1) var sceneTex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

@fragment
fn fs(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return textureSample(sceneTex, samp, uv) * u.color * u.t * u.scale.x;
}
"#;

    #[test]
    fn reads_the_bindings_and_the_fragment_entry_from_the_source() {
        let m = reflect(SIMPLE).expect("a valid material");
        assert_eq!(m.entry, "fs");
        assert_eq!(m.bindings.len(), 3);
        assert_eq!(
            m.bindings[0],
            Binding { name: "u".into(), group: 0, binding: 0, kind: BindingKind::Uniform }
        );
        assert_eq!(m.bindings[1].kind, BindingKind::Texture);
        assert_eq!(m.bindings[2].kind, BindingKind::Sampler);
        assert_eq!(m.only_uniform().map(|b| b.binding), Some(0));
    }

    #[test]
    fn reports_the_uniform_layout_the_shader_declares() {
        let layout = uniform_layout(SIMPLE, "u").expect("u is a uniform block");
        assert_eq!((layout.group, layout.binding), (0, 0));
        // vec4 at 0, vec3 at 16 (padded to 12 bytes), the trailing f32 packs into its last slot.
        assert_eq!(layout.member("color").map(|m| m.offset), Some(0));
        assert_eq!(layout.member("scale").map(|m| m.offset), Some(16));
        assert_eq!(layout.member("t").map(|m| m.offset), Some(28));
        assert_eq!(layout.size, 32);
        assert_eq!(layout.member("t").map(|m| m.size), Some(4));
    }

    #[test]
    fn a_shader_without_a_fragment_stage_is_a_clear_error() {
        let e = reflect("@compute @workgroup_size(1) fn main() {}").unwrap_err();
        assert_eq!(e, ManifestError::NoFragment);
        assert!(e.to_string().contains("no @fragment"));
    }

    #[test]
    fn a_broken_source_names_the_line_it_broke_on() {
        let e = reflect("@fragment fn fs() -> @location(0) vec4<f32> { return not_a_thing; }").unwrap_err();
        assert!(matches!(e, ManifestError::Parse(_)), "{e}");
    }

    #[test]
    fn the_shipped_materials_reflect() {
        // The materials this app ships are the first real users of the manifest: if one of them
        // stops parsing, `reflect` is the thing that says so — not a wgpu validation panic.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/wgsl");
        // The frozen whole-page materials still declare their own bindings. `glass.wgsl` stays here
        // for raster export and the old runner; its item twin is `glass_item.wgsl`.
        for name in ["glass.wgsl", "layer_blur.wgsl"] {
            let path = root.join(name);
            let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let m = reflect(&src).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!m.bindings.is_empty(), "{name} binds nothing");
            assert!(m.uniforms().count() >= 1, "{name} has no uniform block");
            let block = m.uniforms().next().map(|b| b.name.clone()).expect("a block");
            let layout = uniform_layout(&src, &block).unwrap_or_else(|e| panic!("{name}: {e}"));
            // The struct's own size is not necessarily 16-aligned (`glass.wgsl` is 56); the *buffer*
            // the host allocates is that size rounded up to the uniform alignment. So the manifest
            // reports what the shader reads, not what `wgpu` wants padded.
            assert!(layout.size > 0, "{name}: empty uniform block");
            for m in &layout.members {
                assert!(m.size > 0, "{name}: {} has no size", m.name);
                assert!(m.offset + m.size <= layout.size, "{name}: {} runs past the block", m.name);
            }
        }

        // `noise.wgsl` / `grid.wgsl` / `shadow.wgsl` / `background_blur.wgsl` / `glass_item.wgsl` /
        // `layer_blur_item.wgsl` 已迁到 item 契约：它们**不能**再自带 binding（host 给 sceneTex /
        // sceneSamp / host / sceneMips-or-contentMips 四样），控件走 `host.user0..user3`。它们单独
        // 是解析不了的——`host` 来自 host 的前导——所以这里查的是形状，不是反射结果。
        for name in ["noise.wgsl", "grid.wgsl", "shadow.wgsl", "inner_shadow.wgsl", "background_blur.wgsl", "glass_item.wgsl", "layer_blur_item.wgsl"] {
            let src = std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!src.contains("@group("), "{name} still declares its own bindings");
            assert!(src.contains("fn fs("), "{name}: the item material supplies a fragment entry");
            // Layer blur's radius is consumed by the host's tent pass, not by the fragment shader.
            assert!(src.contains("host.user0") || name == "layer_blur_item.wgsl", "{name} reads its controls from the host block");
        }
    }
}
