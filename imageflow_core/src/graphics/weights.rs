/*
 * Copyright (c) Imazen LLC.
 * No part of this project, including this file, may be copied, modified,
 * propagated, or distributed except as permitted in COPYRIGHT.txt.
 * Licensed under the GNU Affero General Public License, Version 3.0.
 * Commercial licenses available at http://imageresizing.net/
 */

/// Named interpolation filter presets mapped to `zenresize::Filter`.
#[repr(C)]
#[derive(Copy, Clone, PartialEq, PartialOrd, Debug)]
pub enum Filter {
    RobidouxFast = 1,
    Robidoux = 2,
    RobidouxSharp = 3,
    Ginseng = 4,
    GinsengSharp = 5,
    Lanczos = 6,
    LanczosSharp = 7,
    Lanczos2 = 8,
    Lanczos2Sharp = 9,
    CubicFast = 10,
    Cubic = 11,
    CubicSharp = 12,
    CatmullRom = 13,
    Mitchell = 14,
    CubicBSpline = 15,
    Hermite = 16,
    Jinc = 17,
    RawLanczos3 = 18,
    RawLanczos3Sharp = 19,
    RawLanczos2 = 20,
    RawLanczos2Sharp = 21,
    Triangle = 22,
    Linear = 23,
    Box = 24,
    CatmullRomFast = 25,
    CatmullRomFastSharp = 26,
    Fastest = 27,
    MitchellFast = 28,
    NCubic = 29,
    NCubicSharp = 30,
    LegacyIDCTFilter = 31,
}

impl From<imageflow_types::Filter> for Filter {
    fn from(filter: imageflow_types::Filter) -> Self {
        match filter {
            imageflow_types::Filter::RobidouxFast => Filter::RobidouxFast,
            imageflow_types::Filter::Robidoux => Filter::Robidoux,
            imageflow_types::Filter::RobidouxSharp => Filter::RobidouxSharp,
            imageflow_types::Filter::Ginseng => Filter::Ginseng,
            imageflow_types::Filter::GinsengSharp => Filter::GinsengSharp,
            imageflow_types::Filter::Lanczos => Filter::Lanczos,
            imageflow_types::Filter::LanczosSharp => Filter::LanczosSharp,
            imageflow_types::Filter::Lanczos2 => Filter::Lanczos2,
            imageflow_types::Filter::Lanczos2Sharp => Filter::Lanczos2Sharp,
            imageflow_types::Filter::Cubic => Filter::Cubic,
            imageflow_types::Filter::CubicSharp => Filter::CubicSharp,
            imageflow_types::Filter::CatmullRom => Filter::CatmullRom,
            imageflow_types::Filter::Mitchell => Filter::Mitchell,
            imageflow_types::Filter::CubicBSpline => Filter::CubicBSpline,
            imageflow_types::Filter::Hermite => Filter::Hermite,
            imageflow_types::Filter::Jinc => Filter::Jinc,
            imageflow_types::Filter::Triangle => Filter::Triangle,
            imageflow_types::Filter::Linear => Filter::Linear,
            imageflow_types::Filter::Box => Filter::Box,
            imageflow_types::Filter::Fastest => Filter::Fastest,
            imageflow_types::Filter::NCubic => Filter::NCubic,
            imageflow_types::Filter::NCubicSharp => Filter::NCubicSharp,
        }
    }
}
