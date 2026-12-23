//! Colour temperature and the rules that repair imported materials: plain
//! numbers and names in, decisions out.

/// Lowest and highest colour temperature accepted, in kelvin. The same range
/// as Blender's own light temperature.
pub const KELVIN_RANGE: (f64, f64) = (800.0, 20000.0);

/// Piecewise Gaussian fit of the CIE 1931 2-degree colour matching
/// functions (Wyman, Sloan and Shirley 2013), wavelength in nm.
fn cie_xyz(nm: f64) -> [f64; 3] {
    let g = |x: f64, mu: f64, lo: f64, hi: f64| {
        let s = if x < mu { lo } else { hi };
        (-0.5 * ((x - mu) / s).powi(2)).exp()
    };
    [
        1.056 * g(nm, 599.8, 37.9, 31.0) + 0.362 * g(nm, 442.0, 16.0, 26.7)
            - 0.065 * g(nm, 501.1, 20.4, 26.2),
        0.821 * g(nm, 568.8, 46.9, 40.5) + 0.286 * g(nm, 530.9, 16.3, 31.1),
        1.217 * g(nm, 437.0, 11.8, 36.0) + 0.681 * g(nm, 459.0, 26.0, 13.8),
    ]
}

/// Linear Rec.709 luminance weights.
const LUMA: [f64; 3] = [0.2126, 0.7152, 0.0722];

/// The colour of a black body at `kelvin` as linear Rec.709 RGB scaled to a
/// luminance of 1, so an emission strength keeps its brightness whatever
/// the temperature (the convention of Blender's light temperature). The
/// temperature is clamped to [`KELVIN_RANGE`].
pub fn blackbody(kelvin: f64) -> [f64; 3] {
    let t = kelvin.clamp(KELVIN_RANGE.0, KELVIN_RANGE.1);
    // Planck's law integrated against the colour matching functions.
    const C2: f64 = 1.438_776_9e-2;
    let mut xyz = [0.0f64; 3];
    let mut nm: f64 = 380.0;
    while nm <= 780.0 {
        let l = nm * 1e-9;
        let p = 1.0 / (l.powi(5) * ((C2 / (l * t)).exp() - 1.0));
        let c = cie_xyz(nm);
        for i in 0..3 {
            xyz[i] += p * c[i];
        }
        nm += 2.0;
    }
    let [x, y, z] = xyz;
    let rgb = [
        (3.240_454_2 * x - 1.537_138_5 * y - 0.498_531_4 * z).max(0.0),
        (-0.969_266 * x + 1.876_010_8 * y + 0.041_556 * z).max(0.0),
        (0.055_643_4 * x - 0.204_025_9 * y + 1.057_225_2 * z).max(0.0),
    ];
    let lum = rgb[0] * LUMA[0] + rgb[1] * LUMA[1] + rgb[2] * LUMA[2];
    rgb.map(|c| c / lum)
}

/// What an image map holds, guessed from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapRole {
    Color,
    Normal,
    /// Height, bump or displacement: grey values for a Bump node.
    Bump,
    Roughness,
    /// Glossiness or smoothness: inverted roughness (gloss-based workflows,
    /// FBX ShininessExponent).
    Gloss,
    Metallic,
    Opacity,
    Specular,
    Occlusion,
    Emission,
}

impl MapRole {
    /// True when the pixels are data and must be read as Non-Color; None
    /// when it depends on the material (specular maps can be either).
    pub fn is_data(self) -> Option<bool> {
        match self {
            MapRole::Color | MapRole::Emission => Some(false),
            MapRole::Specular => None,
            _ => Some(true),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            MapRole::Color => "color",
            MapRole::Normal => "normal",
            MapRole::Bump => "bump",
            MapRole::Roughness => "roughness",
            MapRole::Gloss => "gloss",
            MapRole::Metallic => "metallic",
            MapRole::Opacity => "opacity",
            MapRole::Specular => "specular",
            MapRole::Occlusion => "occlusion",
            MapRole::Emission => "emission",
        }
    }
}

/// Words that name a map: (word, role, certain when it is the whole name).
/// A word that is also an everyday material word ("metal", "rough") is
/// only believed as a suffix, after another word ("Plate_Metal").
const ROLE_TOKENS: &[(&str, MapRole, bool)] = &[
    ("normal", MapRole::Normal, true),
    ("normals", MapRole::Normal, true),
    ("normalmap", MapRole::Normal, true),
    ("normalgl", MapRole::Normal, true),
    ("normaldx", MapRole::Normal, true),
    ("nrm", MapRole::Normal, false),
    ("nor", MapRole::Normal, false),
    ("nrml", MapRole::Normal, false),
    ("norm", MapRole::Normal, false),
    ("bump", MapRole::Bump, true),
    ("bumpmap", MapRole::Bump, true),
    ("height", MapRole::Bump, false),
    ("heightmap", MapRole::Bump, true),
    ("disp", MapRole::Bump, false),
    ("displace", MapRole::Bump, false),
    ("displacement", MapRole::Bump, true),
    ("rough", MapRole::Roughness, false),
    ("roughness", MapRole::Roughness, true),
    ("rgh", MapRole::Roughness, false),
    ("gloss", MapRole::Gloss, false),
    ("glossiness", MapRole::Gloss, true),
    ("glossy", MapRole::Gloss, false),
    ("smoothness", MapRole::Gloss, true),
    ("shininess", MapRole::Gloss, true),
    ("metal", MapRole::Metallic, false),
    ("metallic", MapRole::Metallic, true),
    ("metalness", MapRole::Metallic, true),
    ("opacity", MapRole::Opacity, true),
    ("opac", MapRole::Opacity, false),
    ("alpha", MapRole::Opacity, false),
    ("transparency", MapRole::Opacity, true),
    ("cutout", MapRole::Opacity, false),
    ("spec", MapRole::Specular, false),
    ("specular", MapRole::Specular, true),
    ("refl", MapRole::Specular, false),
    ("reflection", MapRole::Specular, true),
    ("ao", MapRole::Occlusion, false),
    ("occlusion", MapRole::Occlusion, true),
    ("ambientocclusion", MapRole::Occlusion, true),
    ("cavity", MapRole::Occlusion, false),
    ("emission", MapRole::Emission, true),
    ("emissive", MapRole::Emission, true),
    ("emit", MapRole::Emission, false),
    ("selfillum", MapRole::Emission, true),
    ("diffuse", MapRole::Color, true),
    ("diff", MapRole::Color, false),
    ("albedo", MapRole::Color, true),
    ("basecolor", MapRole::Color, true),
    ("color", MapRole::Color, true),
    ("colour", MapRole::Color, true),
    ("col", MapRole::Color, false),
];

/// A role guessed from a name, and whether the name alone is not enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameRole {
    pub role: MapRole,
    /// The whole name is an ambiguous word ("Metal.png"): believe it only
    /// when the image also feeds a data socket (see [`resolve_role`]).
    pub weak: bool,
}

/// Words that follow the role in a file name and say nothing about it:
/// numbers, resolutions ("4K"), versions ("v2"), normal map conventions.
fn is_noise(w: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(w)
        || w.strip_suffix('k').is_some_and(digits)
        || w.strip_prefix('v').is_some_and(digits)
        || matches!(
            w,
            "gl" | "dx"
                | "opengl"
                | "directx"
                | "udim"
                | "uvtile"
                | "tiled"
                | "map"
                | "tex"
                | "texture"
        )
}

/// Guesses what a map holds from an image or file name such as
/// "Brick_Normal_4K.png", "oak-gloss.jpg" or "TilesRoughness". Only the
/// last meaningful word counts, as the suffix it usually is, so
/// "Metal_Plate_01.png" and "Rough_Wood.png" name no role. Directories and
/// the extension are ignored.
pub fn name_role(name: &str) -> Option<NameRole> {
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = match file.rsplit_once('.') {
        Some((s, ext))
            if !s.is_empty()
                && (1..=4).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && ext.chars().any(|c| c.is_ascii_alphabetic()) =>
        {
            s
        }
        _ => file,
    };
    // Blender expands <UVTILE> to u1_v1 through u10_vN. A lone u1 is not a tile.
    let stem = if let Some((base, v)) = stem.rsplit_once('_')
        && let Some((name, u)) = base.rsplit_once(|c: char| !c.is_ascii_alphanumeric())
        && u.strip_prefix(['u', 'U'])
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|n| (1..=10).contains(&n))
        && v.strip_prefix(['v', 'V'])
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|n| n > 0)
    {
        name
    } else {
        stem
    };
    // Split on separators and camelCase humps.
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in stem.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = ch.is_ascii_lowercase();
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    // CamelCase splits OpenGL and DirectX. Check the pair before stripping GL.
    while let [.., last] = words.as_slice() {
        if let [.., prev, _] = words.as_slice()
            && matches!(
                (prev.as_str(), last.as_str()),
                ("open", "gl") | ("direct", "x")
            )
        {
            words.truncate(words.len() - 2);
        } else if is_noise(last) {
            words.pop();
        } else {
            break;
        }
    }
    let last = words.last()?.trim_end_matches(|c: char| c.is_ascii_digit());
    let (_, role, solo) = ROLE_TOKENS.iter().find(|(t, _, _)| *t == last)?;
    Some(NameRole {
        role: *role,
        weak: words.len() == 1 && !solo,
    })
}

/// The role of an image from the first of its names (file, image, label,
/// node) that gives a firm guess, else the first that gives a weak one.
pub fn image_role(names: &[&str]) -> Option<NameRole> {
    let guesses: Vec<NameRole> = names.iter().filter_map(|n| name_role(n)).collect();
    guesses
        .iter()
        .find(|g| !g.weak)
        .or_else(|| guesses.first())
        .copied()
}

/// The role to act on: a weak guess counts only when the image feeds a
/// data socket.
pub fn resolve_role(guess: Option<NameRole>, feeds: &[Feed]) -> Option<MapRole> {
    let g = guess?;
    (!g.weak || feeds.iter().any(|f| f.is_data())).then_some(g.role)
}

/// Where an image texture's Color output goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    /// A colour input of a shader (base colour, emission colour, tints).
    Color,
    /// Another value or vector input of a shader or a Displacement node.
    Data,
    /// A shader's Normal input, directly.
    Normal,
    /// The Color input of a Normal Map node.
    NormalMap,
    /// The Height input of a Bump node.
    BumpHeight,
    /// The Roughness input of a Principled BSDF, directly.
    Roughness,
    /// The Alpha input of a Principled BSDF, directly.
    Alpha,
    /// Any other node (mix, math, ramp, ...): left alone.
    Other,
}

impl Feed {
    /// A socket that takes data, not colour: and not a node in between.
    pub fn is_data(self) -> bool {
        !matches!(self, Feed::Color | Feed::Other)
    }
}

/// One repair the material needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fix {
    /// Read the image as Non-Color: its pixels are data.
    NonColor,
    /// Read the image as sRGB: it is a colour map marked Non-Color.
    Srgb,
    /// Put a Normal Map node between the image and the Normal input(s).
    NormalMapNode,
    /// Put a Bump node between a height map and the Normal input(s).
    BumpNode,
    /// Invert a glossiness map before it drives Roughness.
    InvertGloss,
    /// Wire an unconnected opacity map into Alpha.
    LinkAlpha,
}

impl Fix {
    pub fn name(self) -> &'static str {
        match self {
            Fix::NonColor => "non_color",
            Fix::Srgb => "srgb",
            Fix::NormalMapNode => "normal_map_node",
            Fix::BumpNode => "bump_node",
            Fix::InvertGloss => "invert_gloss",
            Fix::LinkAlpha => "link_alpha",
        }
    }
}

/// An image texture node of a material as the repair rules see it.
#[derive(Debug, Clone, Default)]
pub struct ImageUse {
    /// The role guessed from the image, file or node name.
    pub role: Option<MapRole>,
    /// The image is read as Non-Color now.
    pub non_color: bool,
    /// Float images (EXR, HDR) stay linear: never switched to sRGB.
    pub float: bool,
    /// Where the Color output goes; empty when it is not connected.
    pub feeds: Vec<Feed>,
    /// The material's Principled BSDF has nothing on Normal.
    pub normal_free: bool,
    /// ... nothing on Roughness.
    pub roughness_free: bool,
    /// ... nothing on Alpha.
    pub alpha_free: bool,
}

impl ImageUse {
    /// True when the colour-space rules need to know if the image is float:
    /// asking Blender decodes the pixels, so only ask then.
    pub fn needs_float(&self) -> bool {
        matches!(self.role, Some(MapRole::Color | MapRole::Emission))
            && self.non_color
            && self.feeds.contains(&Feed::Color)
            && !self.feeds.iter().any(|f| f.is_data())
    }
}

/// The repairs one image texture node needs, in the order to apply them.
/// The rules, made for FBX and OBJ imports from other DCC applications:
/// - maps become Non-Color only when every socket they feed takes data (or
///   they are unconnected and named as data maps); a colour input or a node
///   in between (mix, ramp, group) leaves them alone, see [`ambiguity`];
/// - colour maps (named diffuse, albedo, base colour, emission) read as
///   Non-Color become sRGB, unless they are float images or feed data;
/// - a normal map wired straight into Normal or into a Bump node's Height,
///   or left unconnected while Normal is free, gets a Normal Map node;
/// - a bump or height map wired into Normal or a Normal Map node gets a
///   Bump node;
/// - a gloss map wired straight into Roughness, or unconnected while
///   Roughness is free, is inverted;
/// - an unconnected opacity map goes into a free Alpha.
pub fn repair_plan(u: &ImageUse) -> Vec<Fix> {
    let mut fixes = Vec::new();
    let any_color = u.feeds.contains(&Feed::Color);
    let any_data = u.feeds.iter().any(|f| f.is_data());
    let all_data = !u.feeds.is_empty() && u.feeds.iter().all(|f| f.is_data());
    let role_data = u.role.and_then(MapRole::is_data);
    let to_data = if all_data {
        role_data != Some(false)
    } else {
        u.feeds.is_empty() && role_data == Some(true)
    };
    if to_data && !u.non_color {
        fixes.push(Fix::NonColor);
    }
    if matches!(u.role, Some(MapRole::Color | MapRole::Emission))
        && u.non_color
        && !u.float
        && any_color
        && !any_data
    {
        fixes.push(Fix::Srgb);
    }
    let has = |f: Feed| u.feeds.contains(&f);
    let unlinked = u.feeds.is_empty();
    match u.role {
        Some(MapRole::Normal)
            if has(Feed::Normal) || has(Feed::BumpHeight) || (unlinked && u.normal_free) =>
        {
            fixes.push(Fix::NormalMapNode)
        }
        Some(MapRole::Bump) if has(Feed::Normal) || has(Feed::NormalMap) => {
            fixes.push(Fix::BumpNode)
        }
        Some(MapRole::Gloss) if has(Feed::Roughness) || (unlinked && u.roughness_free) => {
            fixes.push(Fix::InvertGloss)
        }
        Some(MapRole::Opacity) if unlinked && u.alpha_free => fixes.push(Fix::LinkAlpha),
        _ => {}
    }
    fixes
}

/// Why a map named for one use is left as it is, when its sockets do not
/// settle it: None when the rules had nothing to doubt.
pub fn ambiguity(u: &ImageUse) -> Option<String> {
    let role = u.role?;
    let colour_role = role.is_data() == Some(false);
    let any_color = u.feeds.contains(&Feed::Color);
    let any_data = u.feeds.iter().any(|f| f.is_data());
    let any_other = u.feeds.contains(&Feed::Other);
    if role.is_data() == Some(true) && !u.non_color {
        if any_color {
            return Some(format!(
                "is named as a {} map but feeds a colour input; colour space kept",
                role.name()
            ));
        }
        if any_other && !any_data {
            return Some(format!(
                "is named as a {} map but reaches its socket through other nodes; colour space kept",
                role.name()
            ));
        }
    }
    if colour_role && u.non_color && !u.float {
        if any_data {
            return Some(format!(
                "is named as a {} map but feeds a data input; colour space kept",
                role.name()
            ));
        }
        if any_other && !any_color {
            return Some(format!(
                "is named as a {} map but reaches its socket through other nodes; colour space kept",
                role.name()
            ));
        }
    }
    None
}

/// Tile numbers of a UDIM set and the file path of each, from a path with
/// a `<UDIM>` (1001, 1002, ...) or `<UVTILE>` (u1_v1, u2_v1, ...) token.
/// None when the path has neither token.
pub fn udim_tile_path(path: &str, tile: u32) -> Option<String> {
    if path.contains("<UDIM>") {
        return Some(path.replace("<UDIM>", &tile.to_string()));
    }
    if path.contains("<UVTILE>") {
        let i = tile.saturating_sub(1001);
        return Some(path.replace("<UVTILE>", &format!("u{}_v{}", i % 10 + 1, i / 10 + 1)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luma(c: [f64; 3]) -> f64 {
        c[0] * LUMA[0] + c[1] * LUMA[1] + c[2] * LUMA[2]
    }

    #[test]
    fn blackbody_6500k_is_near_neutral_and_3000k_is_warm() {
        let d65 = blackbody(6500.0);
        assert!((luma(d65) - 1.0).abs() < 1e-9);
        for c in d65 {
            assert!((c - 1.0).abs() < 0.06, "{d65:?}");
        }
        let warm = blackbody(3000.0);
        assert!((luma(warm) - 1.0).abs() < 1e-9);
        assert!(warm[0] > warm[1] && warm[1] > warm[2], "{warm:?}");
        // Blender 5.2.1 Light.temperature_color at 3000 K: (1.771, 0.844, 0.272).
        for (got, want) in warm.iter().zip([1.771, 0.844, 0.272]) {
            assert!((got - want).abs() < 0.03, "{warm:?}");
        }
        let cold = blackbody(10000.0);
        assert!(cold[2] > cold[1] && cold[1] > cold[0], "{cold:?}");
        // Out-of-range temperatures are clamped.
        assert_eq!(blackbody(100.0), blackbody(800.0));
        assert_eq!(blackbody(1e6), blackbody(20000.0));
    }

    fn role(name: &str) -> Option<MapRole> {
        name_role(name).map(|r| r.role)
    }

    #[test]
    fn map_roles_from_names() {
        let cases = [
            ("Brick_normal.png", Some(MapRole::Normal)),
            ("brick_Normal_4K.png", Some(MapRole::Normal)),
            ("C:\\maps\\Oak_NRM.jpg", Some(MapRole::Normal)),
            ("TilesRoughness", Some(MapRole::Roughness)),
            ("oak-gloss.jpg", Some(MapRole::Gloss)),
            ("Oak_Glossiness.tif", Some(MapRole::Gloss)),
            ("leaf_opacity.png", Some(MapRole::Opacity)),
            ("Wall_Bump.jpg", Some(MapRole::Bump)),
            ("rock_height.exr", Some(MapRole::Bump)),
            ("Steel_Metalness.png", Some(MapRole::Metallic)),
            ("Wood_BaseColor.png", Some(MapRole::Color)),
            ("wood_diffuse_2.jpg", Some(MapRole::Color)),
            ("tile_AO.png", Some(MapRole::Occlusion)),
            ("lamp_emissive.png", Some(MapRole::Emission)),
            ("smooth_concrete_diffuse.png", Some(MapRole::Color)),
            // Conventions and sizes after the role do not hide it.
            ("Brick Wall Normal 4K.png", Some(MapRole::Normal)),
            ("brick_normal_gl.png", Some(MapRole::Normal)),
            ("Brick_Normal_OpenGL.png", Some(MapRole::Normal)),
            ("Brick_Normal_DirectX.png", Some(MapRole::Normal)),
            ("Brick_Normal_opengl.png", Some(MapRole::Normal)),
            ("Brick_Normal_directx.png", Some(MapRole::Normal)),
            ("BrickNormalDirectX_4K.png", Some(MapRole::Normal)),
            ("Brick_Normal_Open.png", None),
            ("Brick_Normal_X.png", None),
            ("brick_normal_map_2k_v3.png", Some(MapRole::Normal)),
            ("Brick_diffuse_v2.png", Some(MapRole::Color)),
            ("wall.<UDIM>.normal.png", Some(MapRole::Normal)),
            ("Normal_Gloss.png", Some(MapRole::Gloss)),
            ("Normal.png", Some(MapRole::Normal)),
            ("brick_normal.001", Some(MapRole::Normal)),
            // Colour images named like materials or objects are not maps.
            ("Metal_Plate_01.png", None),
            ("Rough_Wood.png", None),
            ("Height_Tower_01.jpg", None),
            ("Normal_Brick.png", None),
            ("Alpha_Wolf_fur.png", None),
            ("Disp_Floor.png", None),
            // A directory is not part of the name.
            ("C:/normal/maps/photo.png", None),
            ("/rough/metal/Oak.png", None),
            ("Image Texture.001", None),
            ("Image Texture", None),
            ("photo.png", None),
            ("", None),
            ("4K_01.png", None),
        ];
        for (name, want) in cases {
            assert_eq!(role(name), want, "{name}");
        }
    }

    #[test]
    fn ambiguous_names_need_a_data_socket() {
        // A name that is one everyday material word is only a hint.
        let metal = name_role("Metal.png").unwrap();
        assert!(metal.weak && metal.role == MapRole::Metallic);
        assert!(name_role("Rough.png").unwrap().weak);
        assert!(!name_role("Plate_Metal.png").unwrap().weak);
        assert!(!name_role("Metallic.png").unwrap().weak);
        assert_eq!(resolve_role(Some(metal), &[Feed::Color]), None);
        assert_eq!(resolve_role(Some(metal), &[Feed::Other]), None);
        assert_eq!(resolve_role(Some(metal), &[]), None);
        assert_eq!(
            resolve_role(Some(metal), &[Feed::Data]),
            Some(MapRole::Metallic)
        );
        let firm = name_role("Brick_normal.png");
        assert_eq!(resolve_role(firm, &[]), Some(MapRole::Normal));
        // The first firm name wins over an earlier weak one.
        let r = image_role(&["Metal.png", "Plate_Roughness.png", "Image Texture"]).unwrap();
        assert_eq!(r.role, MapRole::Roughness);
        let r = image_role(&["photo.png", "Rough.png"]).unwrap();
        assert!(r.weak && r.role == MapRole::Roughness);
        assert_eq!(image_role(&["photo.png", "Image Texture"]), None);
    }

    fn plan(role: Option<MapRole>, non_color: bool, feeds: &[Feed]) -> Vec<Fix> {
        repair_plan(&ImageUse {
            role,
            non_color,
            feeds: feeds.to_vec(),
            normal_free: true,
            roughness_free: true,
            alpha_free: true,
            ..Default::default()
        })
    }

    /// (role, Non-Color now, feeds) -> fixes
    type Rule<'a> = (Option<MapRole>, bool, &'a [Feed], &'a [Fix]);

    #[test]
    fn repair_rule_table() {
        use Fix::*;
        use MapRole as R;
        let table: &[Rule<'_>] = &[
            // A normal map read as sRGB and wired straight into Normal.
            (
                Some(R::Normal),
                false,
                &[Feed::Normal],
                &[NonColor, NormalMapNode],
            ),
            // Already correct.
            (Some(R::Normal), true, &[Feed::NormalMap], &[]),
            // A normal map behind a Bump node.
            (Some(R::Normal), true, &[Feed::BumpHeight], &[NormalMapNode]),
            // An unconnected normal map.
            (Some(R::Normal), true, &[], &[NormalMapNode]),
            // A height map in a Normal Map node (OBJ map_Bump, FBX Bump).
            (
                Some(R::Bump),
                false,
                &[Feed::NormalMap],
                &[NonColor, BumpNode],
            ),
            (Some(R::Bump), true, &[Feed::BumpHeight], &[]),
            // FBX ShininessExponent lands on Roughness unchanged.
            (
                Some(R::Gloss),
                false,
                &[Feed::Roughness],
                &[NonColor, InvertGloss],
            ),
            (Some(R::Gloss), true, &[Feed::Other], &[]),
            (Some(R::Roughness), false, &[Feed::Roughness], &[NonColor]),
            (Some(R::Opacity), false, &[], &[NonColor, LinkAlpha]),
            (Some(R::Opacity), true, &[Feed::Alpha], &[]),
            // Colour maps.
            (Some(R::Color), true, &[Feed::Color], &[Srgb]),
            (Some(R::Color), false, &[Feed::Color], &[]),
            (Some(R::Color), true, &[], &[]),
            // Named data but used as colour: a conflict, left alone.
            (Some(R::Normal), false, &[Feed::Color], &[]),
            // Unnamed maps go by what they feed.
            (None, false, &[Feed::Roughness, Feed::Data], &[NonColor]),
            (None, false, &[Feed::Color], &[]),
            (None, false, &[Feed::Other], &[]),
            (None, true, &[Feed::Color], &[]),
            // Specular maps are colour or data depending on the socket.
            (Some(R::Specular), false, &[Feed::Data], &[NonColor]),
            (Some(R::Specular), false, &[Feed::Color], &[]),
            // A node in between (mix, ramp, group) never makes a map data:
            // it may be a colour on its way to Base Color.
            (Some(R::Metallic), false, &[Feed::Other], &[]),
            (Some(R::Normal), false, &[Feed::Other], &[]),
            (Some(R::Roughness), false, &[Feed::Other], &[]),
            (Some(R::Occlusion), false, &[Feed::Other], &[]),
            (
                Some(R::Roughness),
                false,
                &[Feed::Roughness, Feed::Other],
                &[],
            ),
            (Some(R::Metallic), false, &[Feed::Data, Feed::Color], &[]),
            // Data maps of an unconnected image need a certain role.
            (Some(R::Metallic), false, &[], &[NonColor]),
            (None, false, &[], &[]),
            // A colour-named map on data inputs is a conflict, not data.
            (Some(R::Color), false, &[Feed::Roughness], &[]),
            // Inverted once, behind an Invert node: nothing more to do.
            (Some(R::Gloss), true, &[Feed::Other], &[]),
            (Some(R::Gloss), true, &[], &[InvertGloss]),
        ];
        for (role, nc, feeds, want) in table {
            assert_eq!(&plan(*role, *nc, feeds), want, "{role:?} {nc} {feeds:?}");
        }
        // Occupied sockets are not taken over by unconnected maps.
        let busy = ImageUse {
            role: Some(R::Opacity),
            non_color: true,
            ..Default::default()
        };
        assert!(repair_plan(&busy).is_empty());
        // Float colour maps stay linear.
        let exr = ImageUse {
            role: Some(R::Color),
            non_color: true,
            float: true,
            feeds: vec![Feed::Color],
            ..Default::default()
        };
        assert!(repair_plan(&exr).is_empty());
    }

    /// Applies what a repair does to an image's own state, as far as the
    /// rules see it, so the plan can be asked again.
    fn applied(mut u: ImageUse, fixes: &[Fix]) -> ImageUse {
        let swap = |feeds: &mut Vec<Feed>, from: &[Feed], to: Feed| {
            if feeds.is_empty() {
                feeds.push(to);
            }
            for f in feeds.iter_mut() {
                if from.contains(f) {
                    *f = to;
                }
            }
        };
        for f in fixes {
            match f {
                Fix::NonColor => u.non_color = true,
                Fix::Srgb => u.non_color = false,
                Fix::NormalMapNode => swap(
                    &mut u.feeds,
                    &[Feed::Normal, Feed::BumpHeight],
                    Feed::NormalMap,
                ),
                Fix::BumpNode => swap(
                    &mut u.feeds,
                    &[Feed::Normal, Feed::NormalMap],
                    Feed::BumpHeight,
                ),
                Fix::InvertGloss => swap(&mut u.feeds, &[Feed::Roughness], Feed::Other),
                Fix::LinkAlpha => swap(&mut u.feeds, &[], Feed::Alpha),
            }
        }
        u
    }

    #[test]
    fn repair_is_idempotent() {
        use MapRole as R;
        let roles = [
            None,
            Some(R::Color),
            Some(R::Emission),
            Some(R::Normal),
            Some(R::Bump),
            Some(R::Roughness),
            Some(R::Gloss),
            Some(R::Metallic),
            Some(R::Opacity),
            Some(R::Specular),
            Some(R::Occlusion),
        ];
        let feeds = [
            Feed::Color,
            Feed::Data,
            Feed::Normal,
            Feed::NormalMap,
            Feed::BumpHeight,
            Feed::Roughness,
            Feed::Alpha,
            Feed::Other,
        ];
        let mut sets: Vec<Vec<Feed>> = vec![vec![]];
        for a in feeds {
            sets.push(vec![a]);
            for b in feeds {
                sets.push(vec![a, b]);
            }
        }
        for role in roles {
            for nc in [false, true] {
                for set in &sets {
                    let u = ImageUse {
                        role,
                        non_color: nc,
                        feeds: set.clone(),
                        normal_free: true,
                        roughness_free: true,
                        alpha_free: true,
                        ..Default::default()
                    };
                    let first = repair_plan(&u);
                    // A real repair fills the socket it wires into.
                    let mut after = applied(u, &first);
                    after.normal_free = false;
                    after.roughness_free = false;
                    after.alpha_free = false;
                    assert_eq!(
                        repair_plan(&after),
                        vec![],
                        "{role:?} non_color={nc} feeds={set:?} after {first:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn doubts_are_reported_not_acted_on() {
        use MapRole as R;
        let doubt = |role, nc, feeds: &[Feed]| {
            let u = ImageUse {
                role: Some(role),
                non_color: nc,
                feeds: feeds.to_vec(),
                ..Default::default()
            };
            assert!(repair_plan(&u).is_empty(), "{role:?} {feeds:?}");
            ambiguity(&u)
        };
        let m = doubt(R::Metallic, false, &[Feed::Other]).unwrap();
        assert!(m.contains("metallic") && m.contains("other nodes"), "{m}");
        let n = doubt(R::Normal, false, &[Feed::Color]).unwrap();
        assert!(n.contains("colour input"), "{n}");
        let c = doubt(R::Color, true, &[Feed::Roughness]).unwrap();
        assert!(c.contains("data input"), "{c}");
        assert!(doubt(R::Color, true, &[Feed::Other]).is_some());
        // Nothing to doubt: already right, or nothing named.
        assert!(ambiguity(&ImageUse::default()).is_none());
        assert!(doubt(R::Metallic, true, &[Feed::Other]).is_none());
        assert!(doubt(R::Color, false, &[Feed::Other]).is_none());
    }

    #[test]
    fn float_is_only_asked_when_it_matters() {
        let u = |role, nc, feeds: &[Feed]| ImageUse {
            role,
            non_color: nc,
            feeds: feeds.to_vec(),
            ..Default::default()
        };
        assert!(u(Some(MapRole::Color), true, &[Feed::Color]).needs_float());
        assert!(!u(Some(MapRole::Color), false, &[Feed::Color]).needs_float());
        assert!(!u(Some(MapRole::Color), true, &[Feed::Other]).needs_float());
        assert!(!u(Some(MapRole::Normal), true, &[Feed::Color]).needs_float());
        assert!(!u(None, true, &[Feed::Color]).needs_float());
        assert!(!u(Some(MapRole::Color), true, &[Feed::Color, Feed::Data]).needs_float());
    }

    #[test]
    fn tiled_map_names() {
        for file in [
            "Wall_Roughness.<UVTILE>.png",
            "Wall_Roughness.u1_v1.png",
            "Wall_Roughness_u10_v23.exr",
            "Wall_Roughness.<UDIM>.png",
        ] {
            assert_eq!(role(file), Some(MapRole::Roughness), "{file}");
        }
        assert_eq!(role("Wall_Roughness_u1.png"), None);
        assert_eq!(role("Wall_Roughness_u11_v1.png"), None);
    }

    #[test]
    fn udim_paths() {
        assert_eq!(
            udim_tile_path("/t/wall.<UDIM>.png", 1012).as_deref(),
            Some("/t/wall.1012.png")
        );
        assert_eq!(
            udim_tile_path("/t/wall_<UVTILE>.png", 1012).as_deref(),
            Some("/t/wall_u2_v2.png")
        );
        assert_eq!(udim_tile_path("/t/wall.png", 1001), None);
    }
}
