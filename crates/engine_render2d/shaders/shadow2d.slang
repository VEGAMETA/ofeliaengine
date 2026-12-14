// Occluder edges projected into one row per light (ADR 0125).
#include "light_types.hlsli"

[[vk::binding(1, 0)]] [vk::image_format("r32f")] RWTexture2D<float> shadow_rows[];
[[vk::push_constant]] ConstantBuffer<LightInputs> build2d;

// A point source sees the four sides of a square. Distance along each ray is
// the dominant axis of the offset from its centre. No trigonometry per pixel.
float2 square_ray(float u)
{
    float s = u * 4.0;
    float t = frac(s) * 2.0 - 1.0;
    if (s < 1.0) return float2(1.0, t);
    if (s < 2.0) return float2(-t, 1.0);
    if (s < 3.0) return float2(-1.0, -t);
    return float2(t, -1.0);
}

[shader("compute")]
[numthreads(64, 1, 1)]
void shadowStrips(uint3 tid : SV_DispatchThreadID)
{
    LightFrame frame = loadAligned<16>(build2d.frame);
    Light2 light = loadAligned<16>(frame.lights + tid.y);
    if (light.shadow == 0) return;
    bool sun = light.inverse_radius2 == 0.0;
    float u = (float(tid.x) + 0.5) / float(STRIP_WIDTH);
    float2 start = sun
        ? perpendicular2(light.direction) * (light.across_min + u / light.across_inv)
        : light.center;
    float2 ray = sun ? light.direction : square_ray(u);
    float nearest = 3.4e38;
    for (uint j = 0; j < frame.edge_count; ++j)
    {
        float4 edge = loadAligned<16>(frame.edges + j);
        float denom = cross2(ray, edge.zw);
        float2 offset = edge.xy - start;
        if (denom == 0.0) continue;
        float along = cross2(offset, ray) / denom;
        float distance = cross2(offset, edge.zw) / denom;
        if (along >= 0.0 && along <= 1.0 && (sun || distance > 0.0))
            nearest = min(nearest, distance);
    }
    shadow_rows[build2d.strips][tid.xy] = nearest;
}
