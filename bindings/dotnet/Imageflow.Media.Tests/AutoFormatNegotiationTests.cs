using System.Text.Json;
using Imageflow.Media;
using Xunit;

namespace Imageflow.Media.Tests;

public class AutoFormatNegotiationTests
{
    [Theory]
    [InlineData(null, "jpeg,png")]
    [InlineData("", "jpeg,png")]
    [InlineData("image/webp,*/*", "webp,jpeg,png")]
    [InlineData("image/avif,image/webp,image/apng,image/*,*/*;q=0.8", "avif,webp,jpeg,png")]
    [InlineData("image/jxl,image/avif,image/webp", "avif,jxl,webp,jpeg,png")]
    [InlineData("image/avif;q=0, image/webp", "webp,jpeg,png")]
    [InlineData("IMAGE/AVIF", "avif,jpeg,png")]
    public void AllowedFormatsFollowAcceptHeader(string? accept, string expected)
    {
        Assert.Equal(expected, string.Join(",", AutoFormatNegotiation.AllowedFormats(accept)));
    }

    [Fact]
    public void VariantKeyDistinguishesNegotiatedLists()
    {
        string a = AutoFormatNegotiation.VariantKey(AutoFormatNegotiation.AllowedFormats("image/avif,image/webp"));
        string b = AutoFormatNegotiation.VariantKey(AutoFormatNegotiation.AllowedFormats("image/webp"));
        Assert.Equal("auto:avif,webp,jpeg,png", a);
        Assert.NotEqual(a, b);
    }

    [Fact]
    public void EncodeStepIsValidCanonicalJson()
    {
        string fast = AutoFormatNegotiation.EncodeStepJson("out", ["avif", "webp", "jpeg"], "fast", 80);
        using JsonDocument doc = JsonDocument.Parse(fast);
        JsonElement enc = doc.RootElement.GetProperty("encode");
        Assert.Equal("out", enc.GetProperty("output").GetString());
        Assert.Equal("auto", enc.GetProperty("format").GetString());
        Assert.Equal("fast", enc.GetProperty("effort").GetString());
        Assert.Equal(3, enc.GetProperty("allow").GetArrayLength());
        Assert.Equal(80, enc.GetProperty("coding").GetProperty("calibrated_quality").GetInt32());

        string thorough = AutoFormatNegotiation.EncodeStepJson("out", ["avif"], "thorough");
        using JsonDocument doc2 = JsonDocument.Parse(thorough);
        Assert.False(doc2.RootElement.GetProperty("encode").TryGetProperty("coding", out _));

        Assert.Throws<System.ArgumentException>(() => AutoFormatNegotiation.EncodeStepJson("out", [], "fast"));
        Assert.Throws<System.ArgumentOutOfRangeException>(() => AutoFormatNegotiation.EncodeStepJson("out", ["webp"], "slow"));
    }
}
