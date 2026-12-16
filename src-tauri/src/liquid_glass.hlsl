// Shanbay Sill — Native D3D11 HLSL Liquid Glass Pipeline
//
// Optical design synthesizes three MIT-licensed open-source Windows implementations
// (see THIRD_PARTY_NOTICES.md for full attribution):
//   - Quartic continuous-curvature corners, soft shadow & dual-arc rim lighting
//     (wynter-yaxley/atrium-desktop, MIT)
//   - Injective C1 meniscus refraction, smooth corner normals (softClamp) &
//     5-tap anti-aliased footprint integration with RGB dispersion
//     (hicccc77/electron-liquid-glass, MIT)
//   - Linear-sampled 9-tap separable Gaussian blur + sharp-bezel clarity blend
//     (xiruizhang675-cloud/liquid-glass-widget, MIT)
//
// Entry points:
//   - VSMain   : fullscreen triangle (no vertex buffer / input layout)
//   - PSBlur   : 9-tap separable Gaussian via 5 bilinear taps
//   - PSLens   : true-refraction glass rendered directly onto owner HWND swapchain
//   - PSClear  : screenshot-friendly clear glass (no desktop sampling, zero WDA)
//   - PSShadow : outer soft squircle drop shadow for expanded ShadowUnderlay HWND

cbuffer GlassCB : register(b0) {
    float4 surface;   // (surface_w, surface_h, glass_origin_x, glass_origin_y)
    float4 glass;     // (glass_w, glass_h, radius, bezel)
    float4 optics;    // (region_margin, max_bend, aberration, saturation)
    float4 blur_pass; // (step_uv_x, step_uv_y, out_w, out_h)
    float4 valid_uv;  // (min_u, min_v, max_u, max_v)
    float4 tint;      // (r, g, b, base_tint_mix)
    float4 style;     // (is_dark, highlight, shadow_strength, shadow_pad)
    float4 misc;      // (dpi, center_frost, adaptive_scale, opacity_t)
};

Texture2D tex_primary   : register(t0);
Texture2D tex_half      : register(t1);
Texture2D tex_quarter   : register(t2);
SamplerState smp_linear : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float2 clampValid(float2 uv) {
    return clamp(uv, valid_uv.xy, valid_uv.zw);
}

// 4x4 Bayer ordered dither in [-0.46875, +0.46875] LSB: eliminates 8-bit gradient banding
// on flat dark desktops while keeping exact 0/1 endpoints unchanged after UNORM rounding.
float bayerDither(float2 pos_xy) {
    static const float bayer[16] = {
         0.0,  8.0,  2.0, 10.0,
        12.0,  4.0, 14.0,  6.0,
         3.0, 11.0,  1.0,  9.0,
        15.0,  7.0, 13.0,  5.0
    };
    uint2 ip = uint2(pos_xy) & 3u;
    return ((bayer[(ip.y << 2) | ip.x] + 0.5) / 16.0 - 0.5) / 255.0;
}

// 9-tap separable Gaussian evaluated via 5 hardware bilinear taps.
float4 PSBlur(VSOut inp) : SV_Target {
    float2 step_uv = blur_pass.xy;
    float2 uv = clampValid(inp.uv);
    float4 sum = tex_primary.SampleLevel(smp_linear, uv, 0.0) * 0.227027027;
    sum += tex_primary.SampleLevel(smp_linear, clampValid(uv + step_uv * 1.38461538), 0.0) * 0.316216216;
    sum += tex_primary.SampleLevel(smp_linear, clampValid(uv - step_uv * 1.38461538), 0.0) * 0.316216216;
    sum += tex_primary.SampleLevel(smp_linear, clampValid(uv + step_uv * 3.23076923), 0.0) * 0.070270270;
    sum += tex_primary.SampleLevel(smp_linear, clampValid(uv - step_uv * 3.23076923), 0.0) * 0.070270270;
    return sum;
}

// Quartic continuous-curvature corner profile (Apple-style squircle, k = dk/ds = 0).
float2 cornerProfile(float2 b, float r) {
    r = clamp(r, 0.0, min(b.x, b.y));
    float reach = min(r * 1.6, min(b.x, b.y));
    float v = 1.0 - 0.2928932188134525 * r / max(reach, 1e-6);
    float v2 = v * v;
    float a = (abs(b.x - b.y) < 1e-3 && abs(r - b.x) < 1e-3)
        ? 0.0
        : max(0.02, (2.0 * v2 * v2 - v2) / max(1.0 - v2, 1e-6));
    return float2(reach, a);
}

float cornerEdge(float2 q, float2 profile) {
    float r = profile.x;
    float a = profile.y;
    if (r <= 0.0 || min(q.x, q.y) <= 0.0) {
        return max(q.x, q.y) - r;
    }
    float2 v = q / r;
    float2 v2 = v * v;
    float2 den = a + (1.0 - a) * v2;
    float2 deriv = 2.0 * v * v2 * (2.0 * a + (1.0 - a) * v2) / (den * den);
    return (dot(v2 * v2 / den, float2(1.0, 1.0)) - 1.0) * r / max(length(deriv), 1e-6);
}

float sdCorner(float2 q, float r, float a) {
    if (min(q.x, q.y) <= 0.0) {
        return max(q.x, q.y) - r;
    }
    if (r <= 0.0) {
        return length(q);
    }
    float n = length(q);
    float2 v = float2(0.0, 0.0);
    float2 deriv = float2(1.0, 0.0);
    [unroll]
    for (int i = 0; i < 2; ++i) {
        v = q / max(n, 1e-6);
        float2 v2 = v * v;
        float2 den = a + (1.0 - a) * v2;
        float2 f = v2 * v2 / den;
        deriv = 2.0 * v * v2 * (2.0 * a + (1.0 - a) * v2) / (den * den);
        n *= 1.0 + (f.x + f.y - 1.0) / max(dot(v, deriv), 1e-6);
    }
    return (n - r) * dot(v, deriv) / max(length(deriv), 1e-6);
}

float sdGlass(float2 p, float2 half_size, float r, bool exact_edge) {
    if (r <= 0.5) {
        float2 d = abs(p) - half_size;
        return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
    }
    float2 profile = cornerProfile(half_size, r);
    float2 q = abs(p) - half_size + profile.x;
    return exact_edge ? cornerEdge(q, profile) : sdCorner(q, profile.x, profile.y);
}

// Smooth max(q, 0) so corner refraction normals rotate without diagonal creases.
float2 softClamp(float2 q, float soft) {
    return 0.5 * (q + sqrt(q * q + soft * soft));
}

float2 smoothNormal(float2 p, float2 half_size, float r, float dpi) {
    float2 q = abs(p) - half_size + r;
    float2 qs = softClamp(q, max(r * 0.85, 1.5 * dpi));
    return (qs / max(length(qs), 1e-4)) * sign(p + float2(1e-6, 1e-6));
}

float2 toRegionUV(float2 glass_px) {
    float margin = optics.x;
    float2 region_size = glass.xy + margin * 2.0;
    return clampValid((glass_px + margin) / max(region_size, float2(1.0, 1.0)));
}

float3 sampleFrost(float2 uv, float frost_level) {
    float3 sharp = tex_primary.SampleLevel(smp_linear, uv, 0.0).rgb;
    if (frost_level <= 0.001) {
        return sharp;
    }
    float3 half_c = tex_half.SampleLevel(smp_linear, uv, 0.0).rgb;
    if (frost_level <= 0.45) {
        return lerp(sharp, half_c, saturate(frost_level / 0.45));
    }
    float3 qtr_c = tex_quarter.SampleLevel(smp_linear, uv, 0.0).rgb;
    return lerp(half_c, qtr_c, saturate((frost_level - 0.45) / 0.55));
}

// Shared single-layer Fresnel rim & contact hairline (no recessed dark trough groove,
// avoiding the stacked "picture-frame" layering artifact).
// Returns (spec_white, contact_alpha).
float2 evalRim(float2 nrm, float depth, float bezel, float dpi, float highlight, float is_dark, float opacity_t) {
    if (bezel <= 1.0 || depth >= bezel * 1.15) {
        return float2(0.0, 0.0);
    }
    float2 light_dir = normalize(float2(-0.56, -0.83));
    float lit = saturate(dot(nrm, light_dir));
    float back = saturate(dot(nrm, -light_dir));
    float arc = 0.08 + 0.72 * pow(lit, 2.2) + 0.36 * pow(back, 2.8);

    float rim_core = 1.0 - smoothstep(0.0, 1.25 * dpi, depth);
    float rim_soft = 1.0 - smoothstep(0.0, 2.40 * dpi, depth);
    float glow = saturate(1.0 - depth / max(bezel * 0.68, 1.0));
    float glow_fall = pow(glow, 3.6);

    float spec = (rim_core * 0.82 + rim_soft * 0.22) * arc * highlight
               + glow_fall * (0.11 * pow(lit, 1.8) + 0.05 * pow(back, 2.2)) * highlight * (1.0 - 0.55 * opacity_t);

    float outer_line = 1.0 - smoothstep(0.0, 0.95 * dpi, depth);
    float contact_gain = (is_dark > 0.5) ? 0.24 : (0.11 + 0.07 * opacity_t);
    float contact = outer_line * contact_gain * (1.0 - 0.45 * lit);
    return float2(saturate(spec), saturate(contact));
}

float4 PSLens(VSOut inp) : SV_Target {
    float dpi = max(misc.x, 0.75);
    float2 glass_px = inp.pos.xy - surface.zw;
    float2 glass_size = max(glass.xy, float2(1.0, 1.0));
    float2 half_size = glass_size * 0.5;
    float2 p = glass_px - half_size;
    float r = min(glass.z, min(half_size.x, half_size.y) * 0.48);

    float d = sdGlass(p, half_size, r, false);
    float edge_d = sdGlass(p, half_size, r, true);
    float aa = max(fwidth(edge_d), 1e-3);
    float cov = (d < -2.0 * dpi) ? 1.0 : saturate(0.5 - edge_d / aa);
    if (cov <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float depth = max(-d, 0.0);
    float bezel = glass.w;
    float2 disp = float2(0.0, 0.0);
    float2 nrm = float2(0.0, 0.0);
    float edge_w = 0.0;
    float profile = 0.0;

    if (bezel > 1.0 && depth < bezel * 1.15) {
        nrm = smoothNormal(p, half_size, r, dpi);
        if (depth < bezel) {
            float t_rim = saturate(1.0 - depth / bezel);
            edge_w = t_rim * t_rim;
            // Monotonic convex lens cross-section (no S-curve wiggle or inner trough crease).
            float circ = 1.0 - sqrt(saturate(1.0 - t_rim * t_rim));
            profile = lerp(t_rim * t_rim * t_rim, circ, 0.68);
            disp = -nrm * (profile * optics.y);
        }
    }

    // Crisp glossy curved bezel tapering smoothly into the user-selected frost level.
    float center_frost = misc.y;
    float frost = lerp(center_frost, center_frost * 0.12, saturate(edge_w * 1.30));

    float3 col;
    float disp_len2 = dot(disp, disp);
    float ab = optics.z;
    if (disp_len2 > 0.20) {
        float2 tangent = float2(nrm.y, -nrm.x) * sqrt(disp_len2);
        float rs = 0.04 + 0.07 * profile;
        float radial[5] = { 1.0 - 2.0 * rs, 1.0 - rs, 1.0, 1.0 + rs, 1.0 + 2.0 * rs };
        const float lateral[5] = { -0.26, 0.13, 0.0, -0.13, 0.26 };
        const float wts[5] = { 0.14, 0.22, 0.28, 0.22, 0.14 };
        float chroma = ab * (0.042 + 0.045 * profile);
        col = float3(0.0, 0.0, 0.0);
        [unroll]
        for (int i = 0; i < 5; ++i) {
            float2 dvec = disp * radial[i] + tangent * lateral[i];
            float3 sr = sampleFrost(toRegionUV(glass_px + dvec * (1.0 + chroma)), frost);
            float3 sg = sampleFrost(toRegionUV(glass_px + dvec), frost);
            float3 sb = sampleFrost(toRegionUV(glass_px + dvec * (1.0 - chroma)), frost);
            col += wts[i] * float3(sr.r, sg.g, sb.b);
        }
    } else {
        col = sampleFrost(toRegionUV(glass_px + disp), frost);
    }

    // Restraint on vibrancy so near-neutral light/dark desktops never shift green or wash out.
    float is_dark = style.x;
    float highlight = style.y;
    float opacity_t = saturate(misc.w);
    float lum = dot(col, float3(0.2126, 0.7152, 0.0722));
    col = saturate(lerp(lum.xxx, col, optics.w));

    // Smooth contrast-safe theme tint (strictly 0 at opacity 0%, up to 0.94 velvet at 100%).
    float adaptive_scale = saturate(misc.z);
    float eff_tint = tint.w;
    if (adaptive_scale > 0.001) {
        float3 bg_avg = tex_quarter.SampleLevel(smp_linear, toRegionUV(glass_px), 0.0).rgb;
        float bg_luma = dot(bg_avg, float3(0.2126, 0.7152, 0.0722));
        float boost = (is_dark < 0.5)
            ? (1.0 - smoothstep(0.14, 0.54, bg_luma)) * 0.22
            : smoothstep(0.54, 0.94, bg_luma) * 0.16;
        eff_tint += boost * adaptive_scale;
    }
    float bezel_clear = lerp(0.28, 0.04, opacity_t * opacity_t) * edge_w * sqrt(edge_w);
    eff_tint = saturate(eff_tint * (1.0 - bezel_clear));
    col = lerp(col, tint.rgb, eff_tint);

    float2 rim = evalRim(nrm, depth, bezel, dpi, highlight, is_dark, opacity_t);
    col = saturate(col + rim.x);
    float3 contact_rgb = (is_dark > 0.5) ? float3(0.0, 0.0, 0.0) : float3(0.05, 0.08, 0.12);
    col = lerp(col, contact_rgb, rim.y);

    // Subtle monotonic top-down glossy glass sheen (zero at mid/lower half and damped at 0%).
    float sheen_y = saturate(1.0 - glass_px.y / (glass_size.y * 0.42));
    float sheen_gain = (is_dark > 0.5 ? 0.028 : 0.020) * highlight * (0.25 + 0.75 * opacity_t) * (1.0 - 0.65 * opacity_t * opacity_t);
    col = saturate(col + (sheen_y * sheen_y * sheen_y) * sheen_gain + bayerDither(inp.pos.xy));

    return float4(col * cov, cov);
}

// Screenshot-friendly clear glass: zero desktop sampling and zero WDA_EXCLUDEFROMCAPTURE.
// Outputs straight-through transparency at 0% with the exact same single-layer Fresnel rim.
float4 PSClear(VSOut inp) : SV_Target {
    float dpi = max(misc.x, 0.75);
    float2 glass_px = inp.pos.xy - surface.zw;
    float2 glass_size = max(glass.xy, float2(1.0, 1.0));
    float2 half_size = glass_size * 0.5;
    float2 p = glass_px - half_size;
    float r = min(glass.z, min(half_size.x, half_size.y) * 0.48);

    float d = sdGlass(p, half_size, r, false);
    float edge_d = sdGlass(p, half_size, r, true);
    float aa = max(fwidth(edge_d), 1e-3);
    float cov = (d < -2.0 * dpi) ? 1.0 : saturate(0.5 - edge_d / aa);
    if (cov <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float depth = max(-d, 0.0);
    float bezel = glass.w;
    float is_dark = style.x;
    float highlight = style.y;
    float opacity_t = saturate(misc.w);

    float2 nrm = (bezel > 1.0 && depth < bezel * 1.15)
        ? smoothNormal(p, half_size, r, dpi)
        : float2(0.0, 0.0);
    float2 rim = evalRim(nrm, depth, bezel, dpi, highlight, is_dark, opacity_t);

    // Base tint layer (0.0 at 0% -> 0.94 at 100%).
    float base_a = saturate(tint.w);
    float3 out_rgb = tint.rgb;
    float out_a = base_a;

    // Gentle top-down sheen + Fresnel specular (Porter-Duff source-over).
    float sheen_y = saturate(1.0 - glass_px.y / (glass_size.y * 0.42));
    float sheen_a = (sheen_y * sheen_y * sheen_y) * (is_dark > 0.5 ? 0.024 : 0.018) * highlight * (1.0 - 0.65 * opacity_t * opacity_t);
    float spec_a = saturate(rim.x + sheen_a);
    if (spec_a > 1e-4) {
        float na = spec_a + out_a * (1.0 - spec_a);
        out_rgb = (float3(1.0, 1.0, 1.0) * spec_a + out_rgb * out_a * (1.0 - spec_a)) / max(na, 1e-4);
        out_a = na;
    }

    // Outer contact hairline so the edge stays visible over bright/dark desktops at 0%.
    if (rim.y > 1e-4) {
        float3 contact_rgb = (is_dark > 0.5) ? float3(0.0, 0.0, 0.0) : float3(0.05, 0.08, 0.12);
        float na = rim.y + out_a * (1.0 - rim.y);
        out_rgb = (contact_rgb * rim.y + out_rgb * out_a * (1.0 - rim.y)) / max(na, 1e-4);
        out_a = na;
    }

    float dither = (out_a > 0.002 && out_a < 0.998) ? bayerDither(inp.pos.xy) : 0.0;
    float final_a = saturate((out_a + dither) * cov);
    float3 final_rgb = saturate(out_rgb + dither);
    return float4(final_rgb * final_a, final_a);
}

// Soft dual-term exponential drop shadow outside the squircle for expanded ShadowUnderlay HWND.
float4 PSShadow(VSOut inp) : SV_Target {
    float dpi = max(misc.x, 0.75);
    float2 glass_px = inp.pos.xy - surface.zw;
    float2 glass_size = max(glass.xy, float2(1.0, 1.0));
    float2 half_size = glass_size * 0.5;
    float2 p = glass_px - half_size;
    float r = min(glass.z, min(half_size.x, half_size.y) * 0.48);

    float shadow_strength = style.z;
    float shadow_pad = style.w;
    if (shadow_pad <= 0.5 || shadow_strength <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float d = sdGlass(p, half_size, r, false);
    if (d <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float ds = sdGlass(p - float2(0.0, shadow_pad * 0.22), half_size, r, false);
    float edge_fade = 1.0 - smoothstep(shadow_pad * 0.45, max(shadow_pad - 0.5, 1.0), d);
    float dist = (max(ds, 0.0) * 0.74 + d * 0.26) / max(shadow_pad * 0.34, 1.0);
    float ambient = exp(-dist * (0.88 + 0.30 * dist));
    float contact = exp(-d / max(2.2 * dpi, 1.0)) * 0.32;
    float shadow_a = saturate(shadow_strength * (ambient * 0.72 + contact) * edge_fade);
    if (shadow_a > 0.001) {
        shadow_a = saturate(shadow_a + bayerDither(inp.pos.xy));
    }
    return float4(0.0, 0.0, 0.0, shadow_a);
}
