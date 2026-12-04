// Complete the fourth corner of a three-corner rectangle in screen space.
struct Vertex {
    float4 position : SV_Position;
#ifdef WITH_COLOR
    float4 color : COLOR0;
#endif
    float2 uv : TEXCOORD0;
};

float DistanceSquared(float2 a, float2 b) {
    float2 d = a - b;
    return dot(d, d);
}

[maxvertexcount(4)]
void GSMain(triangle Vertex input[3], inout TriangleStream<Vertex> stream) {
    float3 invW = rcp(float3(input[0].position.w, input[1].position.w, input[2].position.w));
    float3 p0 = input[0].position.xyz * invW.x;
    float3 p1 = input[1].position.xyz * invW.y;
    float3 p2 = input[2].position.xyz * invW.z;
    float d01 = DistanceSquared(p0.xy, p1.xy);
    float d12 = DistanceSquared(p1.xy, p2.xy);
    float d20 = DistanceSquared(p2.xy, p0.xy);
    // The longest edge is the diagonal; the remaining corner is the origin.
    uint r = d12 >= max(d01, d20) ? 0 : (d20 >= d01 ? 1 : 2);
    uint a = (r + 1) % 3;
    uint b = (r + 2) % 3;
    Vertex fourth;
    float reciprocal = invW[a] + invW[b] - invW[r];
    float w = rcp(reciprocal);
    fourth.position = float4((input[a].position.xyz * invW[a] +
                             input[b].position.xyz * invW[b] -
                             input[r].position.xyz * invW[r]) * w, w);
    fourth.uv = (input[a].uv * invW[a] + input[b].uv * invW[b] - input[r].uv * invW[r]) * w;
#ifdef WITH_COLOR
    fourth.color = (input[a].color * invW[a] + input[b].color * invW[b] - input[r].color * invW[r]) * w;
#endif
    // Cyclic permutation preserves the first triangle's winding.
    stream.Append(input[r]);
    stream.Append(input[a]);
    stream.Append(input[b]);
    stream.Append(fourth);
    stream.RestartStrip();
}
