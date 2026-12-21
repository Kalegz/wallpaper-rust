cbuffer ShaderConstants : register(b0)
{
    float2 iResolution;
    float  iTime;
    float  iTimeDelta;
    float4 iMouse;
    uint   iFrame;
    float3 _pad;
};

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

float hash21(float2 p)
{
    p = frac(p * float2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return frac(p.x * p.y);
}

float noise(float2 p)
{
    float2 i = floor(p);
    float2 f = frac(p);
    float2 u = f * f * (3.0 - 2.0 * f);

    float a = hash21(i);
    float b = hash21(i + float2(1.0, 0.0));
    float c = hash21(i + float2(0.0, 1.0));
    float d = hash21(i + float2(1.0, 1.0));

    return lerp(lerp(a, b, u.x), lerp(c, d, u.x), u.y);
}

float fbm(float2 p)
{
    float v = 0.0;
    float amp = 0.5;
    float2x2 rot = float2x2(0.80, -0.60, 0.60, 0.80);
    for (int i = 0; i < 4; ++i)
    {
        v += amp * noise(p);
        p = mul(rot, p) * 2.03;
        amp *= 0.5;
    }
    return v;
}

float4 PSMain(VSOut input) : SV_Target
{
    float2 fragCoord = input.uv * iResolution;
    float aspect = iResolution.x / max(iResolution.y, 1.0);
    float2 p = (input.uv - 0.5) * float2(aspect, 1.0);

    float t = iTime * 0.16;

    // Layered domain-warped ribbons
    float2 q = float2(
        fbm(p * 1.45 + float2(t * 0.7, -t * 0.4)),
        fbm(p * 1.45 + float2(-t * 0.5, t * 0.6) + 4.2)
    );

    float2 r = float2(
        fbm(p * 2.1 + 1.4 * q + float2(1.7, 9.2) + t * 0.35),
        fbm(p * 2.1 + 1.4 * q + float2(8.3, 2.8) - t * 0.28)
    );

    float f = fbm(p * 1.7 + 1.2 * r);

    // Deep midnight slate -> teal -> luminous cyan/amber accent
    float3 colBase   = float3(0.025, 0.035, 0.065);
    float3 colMid    = float3(0.055, 0.145, 0.245);
    float3 colAccent = float3(0.110, 0.420, 0.490);
    float3 colWarm   = float3(0.380, 0.230, 0.460);

    float3 col = lerp(colBase, colMid, saturate(f * 1.35));
    col = lerp(col, colAccent, saturate(pow(length(q), 1.6) * 0.85));
    col = lerp(col, colWarm, saturate(pow(saturate(r.y), 2.2) * 0.65));

    // Subtle crisp light ridge
    float ridge = smoothstep(0.58, 0.92, f);
    col += float3(0.16, 0.34, 0.44) * ridge * 0.45;

    // Gentle vignette
    float vig = 1.0 - dot(p * 0.58, p * 0.58);
    col *= saturate(vig);

    // Subtle triangular dither in 8-bit space to prevent gradient banding
    float dither = (hash21(fragCoord + frac(iTime) * 13.37) - 0.5) / 255.0;
    col = saturate(col + dither);

    return float4(col, 1.0);
}
