#define ROOT "DescriptorTable(SRV(t0), visibility=SHADER_VISIBILITY_PIXEL)"

Texture2D<float> sourceDepth : register(t0);

[RootSignature(ROOT)]
float4 vsMain(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

[RootSignature(ROOT)]
float psMain(float4 position : SV_Position) : SV_Depth {
    return sourceDepth.Load(int3(int2(position.xy), 0));
}
