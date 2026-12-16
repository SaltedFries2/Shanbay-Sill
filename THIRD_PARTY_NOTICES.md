# Third-Party Notices

Shanbay Sill vendors or draws design inspiration from the following MIT-licensed open-source software:

1. **Anime.js** (`https://github.com/juliangarnier/anime`, v5.0.1) — MIT License
   - Vendored standalone ESM bundle at `ui/js/vendor/anime.esm.min.js` (Copyright Julian Garnier)
   - Physics spring curves (`spring`), staggered list/detail transitions (`stagger`), and interruptible DOM animation engine (`animate`, `remove`)

2. **Liquid Glass Optical Pipeline & Visual Design** (MIT License)
   - The native Windows `DXGI Desktop Duplication` + `D3D11` + `DirectComposition` + HLSL pipeline in `src-tauri/src/liquid_glass.hlsl` and `src-tauri/src/liquid_glass.rs` draws inspiration from:
     - `wynter-yaxley/atrium-desktop` (MIT) — quartic continuous-curvature squircle silhouette, expanded-pad soft exponential drop shadow, and dual-arc Fresnel rim lighting
     - `hicccc77/electron-liquid-glass` (MIT) — injective C1 meniscus refraction, smooth corner normals (`softClamp`), and 5-tap anti-aliased footprint integration with RGB chromatic dispersion
     - `xiruizhang675-cloud/liquid-glass-widget` (MIT) — linear-sampled 9-tap separable Gaussian blur pyramid and sharp-bezel clarity blend
