// The clear pass consumes a packed position/color stream supplied by the title.
ByteAddressBuffer clearData : register(t0, space3);

struct ClearVertex {
    float4 position : SV_Position;
    nointerpolation float4 color : TEXCOORD0;
};

uint VertexOffset(uint header, uint vertex) {
    return ((header >> 7) & 0x01fffffc) + (((header >> 3) & 60) * vertex);
}

ClearVertex VSMain(uint vertex : SV_VertexID) {
    uint positionHeader = clearData.Load(0);
    uint colorHeader = clearData.Load(12);
    ClearVertex output;
    float3 position = 0;
    output.color = 0;
    if ((positionHeader & 15) == 3)
        position = asfloat(clearData.Load3(VertexOffset(positionHeader, vertex)));
    if ((colorHeader & 15) == 4)
        output.color = asfloat(clearData.Load4(VertexOffset(colorHeader, vertex)));
    output.position = float4(position, 1.0);
    return output;
}

float4 PSMain(ClearVertex input) : SV_Target0 {
    return input.color;
}
