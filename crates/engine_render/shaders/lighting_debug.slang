// Per-viewport GPU lighting diagnostics (E14.4 PR 2, ADR 0073, ADR 0088):
// Separate debug entry points that read existing GPU buffers and atlases directly
// (zero CPU readback, zero changes to normal Lit shaders/pipelines).
//
// Entry points:
// - `debugFullscreenVertex`: full-screen triangle for pixel debug passes.
// - `debugIndirectGiFragment`: pure probe GI irradiance separated from sky fallback.
// - `debugReflectionsFragment`: specular reflections (SSR over probes over sky).
// - `debugProbeVertex`: instanced procedural spheres placed at GPU-relocated probe centers.
// - `debugProbeIrradianceFragment`: probe spheres colored by live octahedral irradiance atlas.
// - `debugProbeStatusFragment`: active (green), relocated (amber), disabled (red) probes.

[[vk::binding(0, 0)]] Texture2D g_textures[];
[[vk::binding(0, 0)]] TextureCube g_cubes[];
[[vk::binding(0, 0)]] TextureCubeArray g_cube_arrays[];
[[vk::binding(2, 0)]] SamplerState g_samplers[];

#include "reflections_common.slang"

static const float PI = 3.14159265;
static const uint IRRADIANCE_TILE = 8;
static const uint IRRADIANCE_INNER = 6;
static const uint MOMENTS_TILE = 16;
static const uint MOMENTS_INNER = 14;
static const float PROBE_OFF = 1.0;

// `GiVolumeData` in gi.rs (96 bytes).
struct GiVolume
{
    float4 origin;
    float4 spacing;
    float4 inv_spacing;
    uint4 counts;
    float4 atlas;
    uint irradiance;
    uint moments;
    uint sampler;
    float view_bias;
};

float2 oct_encode(float3 d)
{
    d /= abs(d.x) + abs(d.y) + abs(d.z);
    float2 o = d.xy;
    if (d.z < 0.0)
        o = (1.0 - abs(o.yx)) * float2(o.x >= 0.0 ? 1.0 : -1.0, o.y >= 0.0 ? 1.0 : -1.0);
    return o;
}

uint probe_index(GiVolume v, uint3 c)
{
    return c.x + v.counts.x * (c.y + v.counts.y * c.z);
}

uint3 probe_coords(GiVolume v, uint index)
{
    uint plane = v.counts.x * v.counts.y;
    return uint3(index % v.counts.x, (index % plane) / v.counts.x, index / plane);
}

uint2 tile_corner(GiVolume v, uint3 c, uint tile)
{
    return uint2(c.x + v.counts.x * c.y, c.z) * tile;
}

float3 rest_position(GiVolume v, uint3 c)
{
    return v.origin.xyz + float3(c) * v.spacing.xyz;
}

float2 tile_texel(uint2 corner, uint inner, float3 d)
{
    return float2(corner) + 1.0 + (oct_encode(d) * 0.5 + 0.5) * float(inner);
}

float3 volume_irradiance(GiVolume v, float4* probes, float3 p, float3 n, float3 to_eye, out float covered)
{
    float3 q = p + n * v.inv_spacing.w + to_eye * v.view_bias;
    float3 grid = (q - v.origin.xyz) * v.inv_spacing.xyz;
    float3 last = float3(v.counts.xyz - 1);
    float3 outside = max(-grid, 0.0) + max(grid - last, 0.0);
    covered = saturate(1.0 - max(outside.x, max(outside.y, outside.z)));
    int3 base = clamp(int3(floor(grid)), int3(0, 0, 0), int3(v.counts.xyz) - 2);
    float3 t = saturate(grid - float3(base));
    float3 sum = 0.0;
    float total = 0.0;
    SamplerState s = g_samplers[v.sampler];
    for (uint i = 0; i < 8; i++)
    {
        uint3 offset = uint3(i, i >> 1, i >> 2) & 1u;
        uint3 c = uint3(base) + offset;
        uint index = probe_index(v, c);
        float4 probe = loadAligned<16>(probes + index);
        if (probe.w == PROBE_OFF)
            continue;
        float3 at = rest_position(v, c) + probe.xyz;
        float3 to_probe = normalize(at - p);
        float facing = (dot(to_probe, n) + 1.0) * 0.5;
        float weight = facing * facing + 0.2;
        float3 from_probe = q - at;
        float distance = length(from_probe);
        float2 m = g_textures[v.moments].SampleLevel(
            s,
            tile_texel(tile_corner(v, c, MOMENTS_TILE), MOMENTS_INNER, from_probe / max(distance, 1e-6)) * v.atlas.zw,
            0.0
        ).xy;
        if (distance > m.x)
        {
            float variance = abs(m.y - m.x * m.x);
            float d = distance - m.x;
            float chebyshev = variance / (variance + d * d);
            weight *= max(chebyshev * chebyshev * chebyshev, 0.0);
        }
        weight = max(weight, 1e-6);
        if (weight < 0.2)
            weight *= weight * weight * 25.0;
        float3 tri = lerp(1.0 - t, t, float3(offset));
        weight *= tri.x * tri.y * tri.z;
        float3 e = g_textures[v.irradiance].SampleLevel(
            s,
            tile_texel(tile_corner(v, c, IRRADIANCE_TILE), IRRADIANCE_INNER, n) * v.atlas.xy,
            0.0
        ).rgb;
        sum += e * weight;
        total += weight;
    }
    if (total <= 0.0)
    {
        covered = 0.0;
        return 0.0;
    }
    return sum / total;
}

// --- Fullscreen vertex ---------------------------------------------------------------

struct FullscreenOut
{
    float4 position : SV_Position;
};

[shader("vertex")]
FullscreenOut debugFullscreenVertex(uint vertex : SV_VulkanVertexID)
{
    float2 ndc = float2((vertex << 1) & 2, vertex & 2) * 2.0 - 1.0;
    FullscreenOut o;
    o.position = float4(ndc, 0.0, 1.0);
    return o;
}

// --- Indirect GI (pure probe GI separated from sky) ----------------------------------

// `GiDebugFrame` in lighting_debug.rs (192 bytes).
struct GiDebugFrame
{
    GiVolume volume;
    float4x4 world_from_clip;
    float4 eye;
    float2 ndc_per_pixel;
    uint2 size;
};

// `GiDebugPush` in lighting_debug.rs (24 bytes).
struct GiDebugPush
{
    GiDebugFrame* frame;
    float4* probes;
    uint depth;
    uint _pad;
};

[[vk::push_constant]]
ConstantBuffer<GiDebugPush> gi_debug_push;

float4 col_of(float4x4 m, uint i)
{
    return float4(m[0][i], m[1][i], m[2][i], m[3][i]);
}

float load_gi_depth(GiDebugFrame* f, int2 xy)
{
    xy = clamp(xy, int2(0, 0), int2(f.size) - 1);
    return g_textures[gi_debug_push.depth].Load(int3(xy, 0)).r;
}

[shader("fragment")]
float4 debugIndirectGiFragment(FullscreenOut input) : SV_Target0
{
    GiDebugFrame* f = gi_debug_push.frame;
    int2 xy = clamp(int2(input.position.xy), int2(0, 0), int2(f.size) - 1);
    float depth = load_gi_depth(f, xy);
    if (depth >= 1.0)
        return float4(0.0, 0.0, 0.0, 1.0);
    float4x4 m = loadAligned<16>(&f.world_from_clip);
    float2 ndc = (float2(xy) + 0.5) * f.ndc_per_pixel + float2(-1.0, -1.0);
    float4 h = mul(m, float4(ndc, depth, 1.0));
    float3 p = h.xyz / h.w;
    float dl = load_gi_depth(f, xy - int2(1, 0));
    float dr = load_gi_depth(f, xy + int2(1, 0));
    float du = load_gi_depth(f, xy - int2(0, 1));
    float dd = load_gi_depth(f, xy + int2(0, 1));
    float sx = abs(dr - depth) < abs(dl - depth) ? 1.0 : -1.0;
    float sy = abs(dd - depth) < abs(du - depth) ? 1.0 : -1.0;
    float4 along_x = col_of(m, 0) * f.ndc_per_pixel.x;
    float4 along_y = col_of(m, 1) * f.ndc_per_pixel.y;
    float4 along_z = col_of(m, 2);
    float4 hx = h + along_x * sx + along_z * ((sx > 0.0 ? dr : dl) - depth);
    float4 hy = h + along_y * sy + along_z * ((sy > 0.0 ? dd : du) - depth);
    float3 dx = (hx.xyz / hx.w - p) * sx;
    float3 dy = (hy.xyz / hy.w - p) * sy;
    float3 n = cross(dy, dx);
    n = n / max(length(n), 1e-20);
    float3 eye = loadAligned<16>(&f.eye).xyz;
    float3 to_eye = normalize(eye - p);
    if (dot(n, to_eye) < 0.0)
        n = -n;
    GiVolume v = loadAligned<16>(&f.volume);
    float covered;
    float3 e = volume_irradiance(v, gi_debug_push.probes, p, n, to_eye, covered);
    // Pure GI irradiance without sky fallback, scaled by 1/PI (white Lambertian albedo).
    return float4((e * covered) / PI, 1.0);
}

// --- Reflections debug pass ----------------------------------------------------------

// `ReflectDebugPush` in lighting_debug.rs (32 bytes).
struct ReflectDebugPush
{
    ReflectFrame* frame;
    uint depth;
    uint nr;
    uint weight;
    uint ssr;
    uint flags; // bit 0: probes, bit 1: ssr, bit 2: env sky fallback
    uint _pad;
};

[[vk::push_constant]]
ConstantBuffer<ReflectDebugPush> reflect_debug_push;

[shader("fragment")]
float4 debugReflectionsFragment(FullscreenOut input) : SV_Target0
{
    ReflectFrame* f = reflect_debug_push.frame;
    int2 pixel = int2(input.position.xy);
    float depth = g_textures[reflect_debug_push.depth].Load(int3(pixel, 0)).r;
    if (depth >= 1.0)
        return float4(0.0, 0.0, 0.0, 1.0);
    float3 weight = g_textures[reflect_debug_push.weight].Load(int3(pixel, 0)).rgb;
    if (max(weight.r, max(weight.g, weight.b)) <= 0.0)
        return float4(0.0, 0.0, 0.0, 1.0);
    float4 nr = g_textures[reflect_debug_push.nr].Load(int3(pixel, 0));
    float3 n = decode_normal(nr.xy);
    float roughness = nr.z;
    float view_depth;
    float3 world = world_position(f, input.position.xy, depth, view_depth);
    float3 v = normalize(read4(&f.camera).xyz - world);
    float3 r = reflect(-v, n);
    uint4 env = read4u(&f.env);
    float lod = roughness * float(max(env.y, 1u) - 1u);
    bool has_probes = (reflect_debug_push.flags & 1u) != 0u;
    bool has_ssr = (reflect_debug_push.flags & 2u) != 0u;
    bool has_env = (reflect_debug_push.flags & 4u) != 0u;
    float3 sky = has_env
        ? g_cubes[env.x].SampleLevel(g_samplers[env.z], r, lod).rgb * read4(&f.params).x
        : 0.0;
    float3 reflection = has_probes
        ? probe_radiance(f, world, r, lod, input.position.xy, view_depth, sky)
        : sky;
    if (has_ssr)
    {
        float4 hit = g_textures[reflect_debug_push.ssr].Load(int3(pixel, 0));
        reflection = reflection * (1.0 - hit.a) + hit.rgb;
    }
    return float4(weight * reflection, 1.0);
}

// --- GI Probe Spheres (irradiance & status directly from GPU buffers) ----------------

static const uint SPHERE_SLICES = 12;
static const uint SPHERE_STACKS = 6;

// `ProbeSphereFrame` in lighting_debug.rs (160 bytes).
struct ProbeSphereFrame
{
    GiVolume volume;
    float4x4 clip_from_world;
};

// `ProbeSpherePush` in lighting_debug.rs (24 bytes).
struct ProbeSpherePush
{
    ProbeSphereFrame* frame;
    float4* probes;
    uint status_mode; // 0: irradiance atlas, 1: active/relocated/disabled status
    uint _pad;
};

[[vk::push_constant]]
ConstantBuffer<ProbeSpherePush> probe_sphere_push;

struct ProbeSphereOut
{
    float4 position : SV_Position;
    float3 normal : NORMAL;
    nointerpolation uint3 coords : TEXCOORD0;
    nointerpolation float4 record : TEXCOORD1;
};

float3 sphere_dir(uint slice, uint stack)
{
    float phi = (float(slice) / float(SPHERE_SLICES)) * (2.0 * PI);
    float theta = (float(stack) / float(SPHERE_STACKS)) * PI;
    float sin_t = sin(theta);
    return float3(sin_t * cos(phi), cos(theta), sin_t * sin(phi));
}

[shader("vertex")]
ProbeSphereOut debugProbeVertex(uint vertex_id : SV_VulkanVertexID, uint instance_id : SV_VulkanInstanceID)
{
    ProbeSphereFrame* f = probe_sphere_push.frame;
    GiVolume v = loadAligned<16>(&f.volume);
    uint3 c = probe_coords(v, instance_id);
    float4 record = loadAligned<16>(probe_sphere_push.probes + instance_id);
    float3 center = rest_position(v, c) + record.xyz;
    float base_radius = clamp(v.spacing.w * 0.14, 0.04, 0.22);
    float radius = (probe_sphere_push.status_mode == 0u && record.w >= 0.5)
        ? base_radius * 0.45
        : base_radius;

    uint cell = vertex_id / 6u;
    uint tri = vertex_id % 6u;
    uint slice = cell % SPHERE_SLICES;
    uint stack = cell / SPHERE_SLICES;

    uint ds = 0u;
    uint dt = 0u;
    if (tri == 1u) { ds = 1u; dt = 0u; }
    else if (tri == 2u) { ds = 0u; dt = 1u; }
    else if (tri == 3u) { ds = 1u; dt = 0u; }
    else if (tri == 4u) { ds = 1u; dt = 1u; }
    else if (tri == 5u) { ds = 0u; dt = 1u; }

    float3 n = sphere_dir(slice + ds, stack + dt);
    float3 world_pos = center + n * radius;
    float4x4 m = loadAligned<16>(&f.clip_from_world);

    ProbeSphereOut o;
    o.position = mul(m, float4(world_pos, 1.0));
    o.normal = n;
    o.coords = c;
    o.record = record;
    return o;
}

[shader("fragment")]
float4 debugProbeIrradianceFragment(ProbeSphereOut input) : SV_Target0
{
    if (input.record.w >= 0.5)
        return float4(0.03, 0.03, 0.04, 1.0);
    ProbeSphereFrame* f = probe_sphere_push.frame;
    GiVolume v = loadAligned<16>(&f.volume);
    float3 n = normalize(input.normal);
    SamplerState s = g_samplers[v.sampler];
    float2 uv = tile_texel(tile_corner(v, input.coords, IRRADIANCE_TILE), IRRADIANCE_INNER, n) * v.atlas.xy;
    float3 e = g_textures[v.irradiance].SampleLevel(s, uv, 0.0).rgb;
    return float4(e / PI, 1.0);
}

[shader("fragment")]
float4 debugProbeStatusFragment(ProbeSphereOut input) : SV_Target0
{
    float3 n = normalize(input.normal);
    float shade = 0.45 + 0.55 * saturate(dot(n, normalize(float3(0.35, 0.85, 0.45))));
    float3 color;
    if (input.record.w >= 0.5)
    {
        // Disabled probe (still inside geometry after relocation).
        color = float3(1.0, 0.10, 0.10);
    }
    else if (length(input.record.xyz) > 1e-3)
    {
        // Relocated probe (moved away from surface/backfaces).
        color = float3(1.0, 0.58, 0.06);
    }
    else
    {
        // Active probe at its rest grid position.
        color = float3(0.16, 0.88, 0.34);
    }
    return float4(color * shade, 1.0);
}
