// Sprite lighting (ADR 0125). Only the lit entry points use these resources.
// CPU layouts in lighting.rs. Storage and sampling use the graph's view indices.
#include "light_types.hlsli"
#define SPRITE_LIGHTING
#include "sprite.hlsli"

[[vk::binding(1, 0)]] [vk::image_format("rgba16f")] RWTexture2D<float4> irradiance[];

[[vk::push_constant]] ConstantBuffer<LightInputs> build2d;

float square_angle(float2 v, float depth)
{
    float2 d = v / max(depth, 1e-20);
    float s = abs(v.x) >= abs(v.y)
        ? (v.x >= 0.0 ? 0.5 + 0.5 * d.y : 2.5 - 0.5 * d.y)
        : (v.y >= 0.0 ? 1.5 - 0.5 * d.x : 3.5 + 0.5 * d.x);
    return s * 0.25;
}

float light_visibility(LightFrame frame, Light2 light, uint row, uint strips,
                       float2 world, float2 offset)
{
    if (light.shadow == 0 || frame.edge_count == 0) return 1.0;
    bool sun = light.inverse_radius2 == 0.0;
    float depth = sun ? dot(world, light.direction) : max(abs(offset.x), abs(offset.y));
    float u = sun
        ? (dot(world, perpendicular2(light.direction)) - light.across_min) * light.across_inv
        : square_angle(offset, depth);
    int column = int(floor(u * float(STRIP_WIDTH)));
    int radius = light.shadow == 2 ? 2 : 0;
    float count = 0.0;
    for (int i = -radius; i <= radius; ++i)
    {
        // Neighbours wrap around a point source. Parallel rays clamp at the view edges.
        int x = sun ? clamp(column + i, 0, int(STRIP_WIDTH) - 1)
                    : ((column + i) & (int(STRIP_WIDTH) - 1));
        float blocker = g_textures[strips].Load(int3(x, int(row), 0)).r;
        count += depth - frame.bias <= blocker ? 1.0 : 0.0;
    }
    return count / float(2 * radius + 1);
}

float3 shade_lights(LightFrame frame, uint strips, float2 pixel, float3 normal)
{
    float2 world = frame.origin + frame.dx * pixel.x + frame.dy * pixel.y;
    uint2 cell = uint2(pixel) / CELL_PIXELS;
    uint address = cell.y * frame.columns + cell.x;
    float3 sum = frame.ambient;
    for (uint word = 0; word < frame.words; ++word)
    {
        uint mask = frame.masks[address + word * frame.plane_size].bits;
        while (mask != 0)
        {
            uint index = word * 32 + uint(firstbitlow(mask));
            mask &= mask - 1;
            Light2 light = loadAligned<16>(frame.lights + index);
            bool sun = light.inverse_radius2 == 0.0;
            float2 delta = sun ? light.direction : world - light.center;
            float d2 = dot(delta, delta);
            float falloff = 1.0 - d2 * light.inverse_radius2;
            if (falloff <= 0.0) continue;
            float attenuation = falloff * falloff;
            if (light.inverse_penumbra > 0.0 && d2 > 0.0)
            {
                float cosine = dot(delta, light.direction) * rsqrt(d2);
                float t = saturate((cosine - light.outer_cos) * light.inverse_penumbra);
                if (t <= 0.0) continue;
                attenuation *= t * t * (3.0 - 2.0 * t);
            }
            float3 incoming = normalize(float3(-delta, light.height));
            float lambert = saturate(dot(normal, incoming));
            float visibility = light_visibility(frame, light, index, strips, world, delta);
            sum += light.color * (attenuation * visibility * lambert);
        }
    }
    return sum;
}

[shader("compute")]
[numthreads(8, 8, 1)]
void lightTexture(uint3 tid : SV_DispatchThreadID)
{
    LightFrame frame = loadAligned<16>(build2d.frame);
    if (any(tid.xy >= frame.map_size)) return;
    float2 pixel = (float2(tid.xy) + 0.5) / (float2(frame.map_size) * frame.inv_extent);
    float3 result = shade_lights(frame, build2d.strips, pixel, float3(0, 0, 1));
    irradiance[build2d.surface][tid.xy] = float4(result, 1.0);
}

// +X points along increasing U, +Y towards the top of the image. Derivatives
// follow the actual UVs including cropping and both kinds of mirroring.
float3 sprite_normal(VertexOut input, LightFrame frame)
{
    if ((input.flags & FLAG_NORMAL) == 0) return float3(0, 0, 1);
    float2 u = ddx(input.uv);
    float2 v = ddy(input.uv);
    float det = cross2(u, v);
    if (det == 0.0) return float3(0, 0, 1);
    float2 right = normalize((frame.dx * v.y - frame.dy * u.y) * sign(det));
    float2 up = normalize((frame.dx * v.x - frame.dy * u.x) * sign(det));
    uint texture = input.flags >> 8;
    uint sampler_index = input.flags & FLAG_SAMPLER_MASK;
    float2 xy = g_textures[NonUniformResourceIndex(texture)].SampleGrad(
        g_samplers[NonUniformResourceIndex(sampler_index)], input.uv, u, v).rg * 2.0 - 1.0;
    float z = sqrt(saturate(1.0 - dot(xy, xy)));
    float3 world = float3(xy.x * right + xy.y * up, z);
    return world * rsqrt(max(dot(world, world), 1e-20));
}

[shader("fragment")]
float4 fragmentLit(VertexOut input) : SV_Target0
{
    float4 base = shade(input);
    if ((input.flags & FLAG_UNLIT) != 0) return base;
    LightFrame frame = loadAligned<16>(push.inputs.frame);
    float3 value = shade_lights(frame, push.inputs.strips, input.position.xy, sprite_normal(input, frame));
    return float4(base.rgb * value, base.a);
}

[shader("fragment")]
float4 fragmentLightTextureFlat(VertexOut input) : SV_Target0
{
    float4 base = shade(input);
    if ((input.flags & FLAG_UNLIT) != 0) return base;
    LightFrame frame = loadAligned<16>(push.inputs.frame);
    float2 uv = input.position.xy * frame.inv_extent;
    float3 value = g_textures[push.inputs.surface].SampleLevel(g_samplers[1], uv, 0.0).rgb;
    return float4(base.rgb * value, base.a);
}

[shader("fragment")]
float4 fragmentLightTexture(VertexOut input) : SV_Target0
{
    float4 base = shade(input);
    if ((input.flags & FLAG_UNLIT) != 0) return base;
    LightFrame frame = loadAligned<16>(push.inputs.frame);
    float2 uv = input.position.xy * frame.inv_extent;
    float3 value;
    if ((input.flags & FLAG_NORMAL) != 0)
        value = shade_lights(frame, push.inputs.strips, input.position.xy, sprite_normal(input, frame));
    else
        value = g_textures[push.inputs.surface].SampleLevel(g_samplers[1], uv, 0.0).rgb;
    return float4(base.rgb * value, base.a);
}
