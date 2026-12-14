// Layout shared by 2D lighting and the shadow strip pass (lighting.rs).
static const uint STRIP_WIDTH = 1024;
static const uint CELL_PIXELS = 32;
static const uint FLAG_NORMAL = 0x40;
static const uint FLAG_UNLIT = 0x80;

struct Light2
{
    float2 center;
    float inverse_radius2;
    float height;
    float3 color;
    uint shadow;
    float2 direction;
    float outer_cos;
    float inverse_penumbra;
    float across_min;
    float across_inv;
    uint2 pad;
};

// A word has the same 4-byte stride as the CPU's u32. Keep a distinct
// pointee type here. With a bare uint* the Radeon 26.8.1 driver read
// zero for every cell in both lighting paths (Slang 2026.18.3, -O).
struct LightMask
{
    uint bits;
};

struct LightFrame
{
    Light2* lights;
    float4* edges;
    LightMask* masks;
    uint words;
    uint columns;
    float2 origin;
    float2 dx;
    float2 dy;
    float2 inv_extent;
    float3 ambient;
    float bias;
    uint edge_count;
    uint plane_size;
    uint2 map_size;
};

struct LightInputs
{
    LightFrame* frame;
    uint strips;
    uint surface;
};

float2 perpendicular2(float2 d)
{
    return float2(-d.y, d.x);
}

float cross2(float2 a, float2 b)
{
    return a.x * b.y - a.y * b.x;
}
