// 2D quads: sprites and SDF shapes (rounded rectangles, circles, capsules, outlines) in one
// pipeline. Instances are read through a buffer device address, in submission order, via
// a draw-order index array when sorting moved anything (the CPU then writes 4 bytes per
// quad in order instead of gathering 64-byte instances); textures and samplers come from
// the bindless arrays, so texture changes never split a draw. Colors are linear; the
// output is premultiplied (alpha 0 = additive, sharing the pipeline with alpha blending).
//
// The rounded-box distance follows Inigo Quilez's "2D distance functions" article (the
// formula, re-derived here with per-quadrant radii; no code copied).

#include "sprite.hlsli"

// `position`: place in the draw order; `corner`: 0..3 → (−,−) (+,−) (−,+) (+,+).
VertexOut emit(uint position, uint corner)
{
    uint index = (push.view_flags & VIEW_INDIRECT) != 0 ? push.order[position] : position;
    Instance inst = push.instances[index];
    float2 half_size = float2(length(inst.axis_x), length(inst.axis_y));
    float2 unit_x = inst.axis_x / max(half_size.x, 1e-20);
    float2 unit_y = inst.axis_y / max(half_size.y, 1e-20);
    float2 grow = (inst.flags & FLAG_SDF) != 0 ? float2(push.aa_expand, push.aa_expand) : float2(0.0, 0.0);
    float2 c = float2((corner & 1) != 0 ? 1.0 : -1.0, (corner & 2) != 0 ? 1.0 : -1.0);
    float2 local = c * (half_size + grow);
    float2 world = inst.center + unit_x * local.x + unit_y * local.y;

    // UVs span the unexpanded quad. The image's top (v = min) is at the quad's local +y
    // edge in y-up views and at its local −y edge in y-down views, so unrotated sprites
    // are upright in both.
    float2 t = local / max(half_size, float2(1e-20, 1e-20)) * 0.5 + 0.5;
    if ((push.view_flags & VIEW_Y_DOWN) == 0)
    {
        t.y = 1.0 - t.y;
    }
    VertexOut o;
    o.position = mul(push.clip_from_world, float4(world, 0.0, 1.0));
    o.uv = lerp(inst.uv.xy, inst.uv.zw, t);
    o.local = local;
    o.color = float4(unpack_half2(inst.color.x), unpack_half2(inst.color.y));
    o.radii = float4(unpack_half2(inst.radii.x), unpack_half2(inst.radii.y));
    o.half_size = half_size;
    o.texture = inst.texture;
    o.flags = inst.flags;
    return o;
}

// Vertex and instance indices use the Vulkan semantics (they include the draw's vertex
// offset / first vertex / first instance); SV_VertexID and SV_InstanceID follow D3D and
// exclude them.

// Indexed draws with a shared index buffer (0 1 2 2 1 3 + 4k): four vertex invocations per
// quad; the draw's vertex offset selects the first instance.
[shader("vertex")]
VertexOut vertexIndexed(uint vertex_id : SV_VulkanVertexID)
{
    return emit(vertex_id >> 2, vertex_id & 3);
}

static const uint LIST_CORNERS[6] = { 0, 1, 2, 2, 1, 3 };

// Non-indexed draws, six vertices per quad.
[shader("vertex")]
VertexOut vertexList(uint vertex_id : SV_VulkanVertexID)
{
    return emit(vertex_id / 6, LIST_CORNERS[vertex_id % 6]);
}

// One six-vertex instance per quad.
[shader("vertex")]
VertexOut vertexInstanced(uint vertex_id : SV_VulkanVertexID, uint instance_id : SV_VulkanInstanceID)
{
    return emit(instance_id, LIST_CORNERS[vertex_id]);
}

[shader("fragment")]
float4 fragmentMain(VertexOut input) : SV_Target0
{
    return shade(input);
}

// A tile chunk of a flat tile layer (ADR 0125's E13-3b): one quad over 32 × 32 cells, `uv`
// the cell coordinate (x right, y up). The chunk's record (its address in `texture` and the
// flags' top 16 bits) holds the table's offset from it, 3 spare words, then the cells row by
// row from the bottom: 0 empty, else a tile of the table plus one (20 bits) and its
// orientation above (1 flip x, 2 flip y, 4 transpose). The table gives each tile its image
// and region; sampled with the gradients of the continuous cell coordinate, so the mip level
// does not jump at tile borders.
struct TileEntry
{
    float4 uv;      // min.xy, max.xy; the tile's top at min v
    uint texture;   // bindless sampled-image index or NO_TEXTURE
    uint sampler;
    uint2 spare;
};

[shader("fragment")]
float4 fragmentTiles(VertexOut input) : SV_Target0
{
    uint64_t address = (uint64_t(input.flags >> 16) << 32) | uint64_t(input.texture);
    uint* record = (uint*)address;
    float2 p = input.uv;
    int2 cell = clamp(int2(floor(p)), int2(0, 0), int2(31, 31));
    uint value = record[4 + cell.y * 32 + cell.x];
    if (value == 0)
    {
        discard;
    }
    // The table's offset is signed (tables come before their chunks): added in 64 bits,
    // since a pointer plus a negative `int` wraps as an unsigned 32-bit offset.
    int64_t table_offset = int64_t(int(record[0])) * 4;
    TileEntry* table = (TileEntry*)(address + uint64_t(table_offset));
    TileEntry tile = table[(value & 0xFFFFFu) - 1u];
    if (tile.texture == NO_TEXTURE)
    {
        discard;
    }
    uint orientation = value >> 20;
    float2 f = p - float2(cell);
    float2 gx = ddx(p);
    float2 gy = ddy(p);
    if ((orientation & 4u) != 0)
    {
        f = f.yx;
        gx = gx.yx;
        gy = gy.yx;
    }
    if ((orientation & 1u) != 0)
    {
        f.x = 1.0 - f.x;
    }
    if ((orientation & 2u) != 0)
    {
        f.y = 1.0 - f.y;
    }
    float2 size = tile.uv.zw - tile.uv.xy;
    // Up in the cell is up the image: v runs from the tile's bottom (max) to its top (min).
    float2 uv = float2(tile.uv.x + f.x * size.x, tile.uv.w - f.y * size.y);
    float4 color = input.color * g_textures[NonUniformResourceIndex(tile.texture)].SampleGrad(
        g_samplers[NonUniformResourceIndex(tile.sampler)], uv, gx * size, gy * size);
    return float4(color.rgb * (color.a * push.white), color.a);
}

// UI placed in the scene (ADR 0091): hidden where the scene drew something in front of it.
// The scene's depth runs from 0 at the near plane to 1 at the far plane, at the render size;
// the canvas is drawn with the same projection, so their depths compare.
[shader("fragment")]
float4 fragmentDepthTested(VertexOut input) : SV_Target0
{
    int2 texel = int2(input.position.xy * push.depth_scale);
    float scene = g_textures[NonUniformResourceIndex(push.depth_texture)].Load(int3(texel, 0)).r;
    if (input.position.z > scene + push.depth_bias)
    {
        discard;
    }
    return shade(input);
}
