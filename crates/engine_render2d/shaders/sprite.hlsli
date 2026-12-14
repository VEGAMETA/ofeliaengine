// Shared definitions for the lit and unlit sprite variants. The ordinary
// push block remains 112 bytes. Only lit draws use the final 16 bytes.
[[vk::binding(0, 0)]] Texture2D g_textures[];
[[vk::binding(2, 0)]] SamplerState g_samplers[];

static const uint NO_TEXTURE = 0xFFFFFFFFu;
static const uint FLAG_SAMPLER_MASK = 0x7u; // bits 0-2: bindless sampler index
static const uint FLAG_SDF = 0x8u;          // bit 3: shape with an antialiased SDF edge
static const uint FLAG_ADDITIVE = 0x10u;    // bit 4: output alpha 0 (adds under premultiplied blending)
static const uint FLAG_TILES = 0x20u;       // bit 5: a tile chunk (fragmentTiles): `texture` and
                                            // bits 16-31 its record's address
                                            // bits 16-31: f16 outline thickness (0 = filled)

struct Instance
{
    float2 axis_x;  // half-extent vectors of the quad in world units
    float2 axis_y;
    float2 center;
    uint2 color;    // f16×4, linear, straight alpha
    float4 uv;      // min.xy, max.xy
    uint texture;   // bindless sampled-image index or NO_TEXTURE
    uint flags;
    uint2 radii;    // f16×4 corner radii in world units, quadrants (+,+) (−,+) (−,−) (+,−)
};

struct Push
{
    float4x4 clip_from_world;
    Instance* instances;  // in submission order
    uint* order;          // draw position → instance index (when VIEW_INDIRECT is set)
    float aa_expand;      // world units per pixel: SDF quads grow by this for the edge ramp
    uint view_flags;
    float white;          // output value of white: 1, or SDR white in scRGB units for HDR
                          // output (ADR 0038); 1 for multiplied quads (factors, not light)
    uint depth_texture;   // fragmentDepthTested: the scene's depth, a bindless index
    float2 depth_scale;   // target pixel → depth texel (the render size over the output's)
    float depth_bias;     // a fragment is hidden when deeper than the scene by more
    uint _pad;
#ifdef SPRITE_LIGHTING
    LightInputs inputs;
#endif
};

static const uint VIEW_Y_DOWN = 1;   // world +y points down on screen (pixel/UI views)
static const uint VIEW_INDIRECT = 2; // instances are drawn through `order`

[[vk::push_constant]]
ConstantBuffer<Push> push;

struct VertexOut
{
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float2 local : TEXCOORD1;          // position from the center along the axes, world units
    nointerpolation float4 color : COLOR0;
    nointerpolation float4 radii : TEXCOORD2;
    nointerpolation float2 half_size : TEXCOORD3;
    nointerpolation uint texture : TEXCOORD4;
    nointerpolation uint flags : TEXCOORD5;
};

// Half → float by rebiasing the exponent with one multiply (2^112), without the Float16 /
// Int16 capabilities that Slang's f16tof32 declares. Half subnormals may flush to zero;
// infinities and NaNs are not expected.
float half_to_float(uint h)
{
    float magnitude = asfloat((h & 0x7FFFu) << 13) * asfloat(0x77800000u);
    return asfloat(asuint(magnitude) | ((h & 0x8000u) << 16));
}

float2 unpack_half2(uint v)
{
    return float2(half_to_float(v & 0xFFFFu), half_to_float(v >> 16));
}

// Signed distance to a box of half size `b` with per-quadrant corner radii `r`.
float sd_round_box(float2 p, float2 b, float4 r)
{
    float2 side = p.x > 0.0 ? r.xw : r.yz;  // (upper, lower) radius on this side
    float radius = p.y > 0.0 ? side.x : side.y;
    float2 q = abs(p) - b + radius;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - radius;
}

float4 shade(VertexOut input)
{
    float4 color = input.color;
    // World units per pixel, rotation invariant; `local` is affine, so its derivatives
    // are constant over the quad.
    float2 dx = ddx(input.local);
    float2 dy = ddy(input.local);
    float pixel = sqrt(0.5 * (dot(dx, dx) + dot(dy, dy)));
    if (input.texture != NO_TEXTURE)
    {
        uint sampler_index = input.flags & FLAG_SAMPLER_MASK;
        color *= g_textures[NonUniformResourceIndex(input.texture)].Sample(
            g_samplers[NonUniformResourceIndex(sampler_index)], input.uv);
    }
    if ((input.flags & FLAG_SDF) != 0)
    {
        float d = sd_round_box(input.local, input.half_size, input.radii);
        float thickness = half_to_float(input.flags >> 16);
        if (thickness > 0.0)
        {
            d = abs(d + 0.5 * thickness) - 0.5 * thickness;
        }
        color.a *= saturate(0.5 - d / max(pixel, 1e-20));
    }
    float alpha = (input.flags & FLAG_ADDITIVE) != 0 ? 0.0 : color.a;
    return float4(color.rgb * (color.a * push.white), alpha);
}
