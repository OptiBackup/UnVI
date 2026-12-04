//! Geometry programs that complete console rectangle lists for a vertex program, the
//! generated form of `unvi-shaders/src/native_rectangle_geometry.hlsl`: the longest
//! screen-space edge is the diagonal, the remaining corner is the origin, and the fourth
//! corner mirrors it with perspective-correct attributes.

use std::fmt::Write;

use crate::signature::Element;

/// HLSL of the geometry program for a vertex program with these outputs, or `None` when
/// an output is a system value other than the position.
pub fn geometry(outputs: &[Element]) -> Option<String> {
    if !outputs.iter().any(|e| e.system == 1) || outputs.iter().any(|e| !matches!(e.system, 0 | 1))
    {
        return None;
    }
    let mut members = String::new();
    let mut fourth = String::new();
    for element in outputs.iter().filter(|e| e.system == 0) {
        let name = element.member("o");
        writeln!(
            members,
            "    {} {name} : {};",
            element.hlsl_type(element.count()),
            element.semantic()
        )
        .unwrap();
        // Integers are not interpolated: the fourth corner keeps the origin's.
        if matches!(element.component, 1 | 2) {
            writeln!(fourth, "    fourth.{name} = input[r].{name};").unwrap();
        } else {
            writeln!(
                fourth,
                "    fourth.{name} = (input[a].{name} * invW[a] + input[b].{name} * invW[b] - input[r].{name} * invW[r]) * w;"
            )
            .unwrap();
        }
    }
    Some(format!(
        r#"struct Vertex {{
    float4 position : SV_Position;
{members}}};

float DistanceSquared(float2 a, float2 b) {{
    float2 d = a - b;
    return dot(d, d);
}}

[maxvertexcount(4)]
void Main(triangle Vertex input[3], inout TriangleStream<Vertex> stream) {{
    float3 invW = rcp(float3(input[0].position.w, input[1].position.w, input[2].position.w));
    float3 p0 = input[0].position.xyz * invW.x;
    float3 p1 = input[1].position.xyz * invW.y;
    float3 p2 = input[2].position.xyz * invW.z;
    float d01 = DistanceSquared(p0.xy, p1.xy);
    float d12 = DistanceSquared(p1.xy, p2.xy);
    float d20 = DistanceSquared(p2.xy, p0.xy);
    uint r = d12 >= max(d01, d20) ? 0 : (d20 >= d01 ? 1 : 2);
    uint a = (r + 1) % 3;
    uint b = (r + 2) % 3;
    Vertex fourth;
    float w = rcp(invW[a] + invW[b] - invW[r]);
    fourth.position = float4((input[a].position.xyz * invW[a] +
                             input[b].position.xyz * invW[b] -
                             input[r].position.xyz * invW[r]) * w, w);
{fourth}    stream.Append(input[r]);
    stream.Append(input[a]);
    stream.Append(input[b]);
    stream.Append(fourth);
    stream.RestartStrip();
}}
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(name: &str, system: u32, component: u32, mask: u8) -> Element {
        Element {
            name: name.into(),
            index: 0,
            system,
            component,
            register: 0,
            mask,
        }
    }

    #[test]
    fn floats_are_extrapolated_and_integers_kept() {
        let source = geometry(&[
            element("SV_Position", 1, 3, 0xf),
            element("TEXCOORD", 0, 3, 0x3),
            element("BLENDINDICES", 0, 1, 0x1),
        ])
        .unwrap();
        assert!(source.contains(
            "fourth.o_TEXCOORD0 = (input[a].o_TEXCOORD0 * invW[a] + input[b].o_TEXCOORD0 * invW[b] - input[r].o_TEXCOORD0 * invW[r]) * w;"
        ));
        assert!(source.contains("fourth.o_BLENDINDICES0 = input[r].o_BLENDINDICES0;"));
        assert!(geometry(&[element("TEXCOORD", 0, 3, 0x3)]).is_none());
        assert!(
            geometry(&[
                element("SV_Position", 1, 3, 0xf),
                element("SV_ClipDistance", 2, 3, 1)
            ])
            .is_none()
        );
    }
}
