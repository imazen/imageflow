using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;
using Imageflow.Media;
using Xunit;

namespace Imageflow.Media.Tests;

public class ImageContentTypeTests
{
    private static byte[] Ftyp(string major, params string[] compatible)
    {
        int size = 16 + 4 * compatible.Length;
        var bytes = new List<byte>(size + 16);
        var sizeBytes = new byte[4];
        BinaryPrimitives.WriteUInt32BigEndian(sizeBytes, (uint)size);
        bytes.AddRange(sizeBytes);
        bytes.AddRange(Encoding.ASCII.GetBytes("ftyp"));
        bytes.AddRange(Encoding.ASCII.GetBytes(major));
        bytes.AddRange(new byte[4]);
        foreach (string c in compatible)
        {
            bytes.AddRange(Encoding.ASCII.GetBytes(c));
        }
        bytes.AddRange(new byte[16]);
        return bytes.ToArray();
    }

    public static IEnumerable<object[]> Signatures()
    {
        yield return [new byte[] { 0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, (byte)'J', (byte)'F', (byte)'I', (byte)'F', 0, 1 }, "image/jpeg"];
        yield return [new byte[] { 0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13 }, "image/png"];
        yield return [Encoding.ASCII.GetBytes("GIF89a\u0001\0\u0001\0\0\0"), "image/gif"];
        yield return [Encoding.ASCII.GetBytes("RIFF$\0\0\0WEBPVP8 "), "image/webp"];
        yield return [Ftyp("avif", "mif1", "miaf"), "image/avif"];
        yield return [Ftyp("avis", "msf1"), "image/avif"];
        yield return [Ftyp("mif1", "avif", "miaf"), "image/avif"];
        yield return [Ftyp("heic", "mif1"), "image/heic"];
        yield return [Ftyp("mif1", "heic"), "image/heic"];
        yield return [new byte[] { 0xFF, 0x0A, 0xFA, 0x7F, 0, 0, 0, 0, 0, 0, 0, 0 }, "image/jxl"];
        yield return [new byte[] { 0, 0, 0, 0x0C, (byte)'J', (byte)'X', (byte)'L', (byte)' ', 0x0D, 0x0A, 0x87, 0x0A, 0, 0, 0, 0x14 }, "image/jxl"];
        yield return [Encoding.ASCII.GetBytes("BM6\0\0\0\0\0\0\06\0"), "image/bmp"];
        yield return [new byte[] { (byte)'I', (byte)'I', 42, 0, 8, 0, 0, 0, 0, 0, 0, 0 }, "image/tiff"];
        yield return [new byte[] { (byte)'M', (byte)'M', 0, 42, 0, 0, 0, 8, 0, 0, 0, 0 }, "image/tiff"];
        yield return [new byte[] { 0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0 }, "image/x-icon"];
    }

    [Theory]
    [MemberData(nameof(Signatures))]
    public void DetectsEverySupportedSignature(byte[] data, string expected)
    {
        Assert.Equal(expected, ImageContentType.Detect(data));
    }

    [Fact]
    public void NonImageIsoBmffIsNotReportedAsAvif()
    {
        // MP4 / MOV / generic ISOBMFF must never be labelled image/avif just for having `ftyp`.
        Assert.Equal(ImageContentType.OctetStream, ImageContentType.Detect(Ftyp("isom", "iso2", "mp41")));
        Assert.Equal(ImageContentType.OctetStream, ImageContentType.Detect(Ftyp("qt  ")));
        // A mif1 file whose compatible brands are neither AVIF nor HEIC is unknown.
        Assert.Equal(ImageContentType.OctetStream, ImageContentType.Detect(Ftyp("mif1", "miaf")));
    }

    [Fact]
    public void ShortOrUnknownPayloadsFallBack()
    {
        Assert.Equal(ImageContentType.OctetStream, ImageContentType.Detect(Array.Empty<byte>()));
        Assert.Equal(ImageContentType.OctetStream, ImageContentType.Detect(new byte[] { 0xFF }));
        Assert.Null(ImageContentType.TryDetect(Encoding.ASCII.GetBytes("plain text, not an image")));
    }

    [Fact]
    public void ReadsMimeFromV2ExecuteResponse()
    {
        const string resp = "{\"success\":true,\"code\":200,\"message\":\"OK\",\"data\":{\"outputs\":[{\"slot\":\"out\",\"kind\":\"still\",\"mime\":\"image/avif\",\"bytes\":10,\"width\":4,\"height\":4}],\"warnings\":[]}}";
        Assert.Equal("image/avif", ImageContentType.FromV2ExecuteResponse(resp));
        Assert.Null(ImageContentType.FromV2ExecuteResponse("{\"data\":{\"outputs\":[]}}"));
        Assert.Null(ImageContentType.FromV2ExecuteResponse("not json"));
        Assert.Null(ImageContentType.FromV2ExecuteResponse(null));
    }
}
