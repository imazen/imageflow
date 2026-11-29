using System;
using System.Buffers.Binary;
using System.Text.Json;

namespace Imageflow.Media;

/// <summary>
/// Signature-based image MIME detection mirroring <c>zencodec</c>'s common format registry
/// (the table <c>imageflow_core::media::probe::detect_mime_type</c> uses), for payloads whose
/// authoritative MIME type was not recorded, such as bytes read back from a disk cache.
/// </summary>
/// <remarks>
/// ISOBMFF payloads are classified by their <c>ftyp</c> brands, never by the presence of an
/// <c>ftyp</c> box alone: AVIF needs a major brand of <c>avif</c>/<c>avis</c> (or a
/// <c>mif1</c>/<c>msf1</c> major brand listing one of them), HEIC the same with the HEVC brands,
/// and MP4/MOV files are not reported as images. JPEG XL is recognized both as a bare
/// codestream (<c>FF 0A</c>) and as an ISOBMFF-style container (<c>00 00 00 0C 'JXL ' 0D 0A 87 0A</c>).
/// </remarks>
public static class ImageContentType
{
    /// <summary>Fallback returned by <see cref="Detect"/> for unrecognized payloads.</summary>
    public const string OctetStream = "application/octet-stream";

    private static ReadOnlySpan<byte> PngSignature => [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    private static ReadOnlySpan<byte> JxlContainerSignature => [0x00, 0x00, 0x00, 0x0C, (byte)'J', (byte)'X', (byte)'L', (byte)' ', 0x0D, 0x0A, 0x87, 0x0A];

    private static readonly string[] AvifBrands = ["avif", "avis"];
    private static readonly string[] HeicBrands = ["heic", "heix", "hevc", "hevx", "heim", "heis", "hevm", "hevs"];

    /// <summary>
    /// Detect the primary MIME type of an encoded image, or <see cref="OctetStream"/> when no
    /// known image signature matches.
    /// </summary>
    public static string Detect(ReadOnlySpan<byte> data) => TryDetect(data) ?? OctetStream;

    /// <summary>
    /// Detect the primary MIME type of an encoded image, or <c>null</c> when no known image
    /// signature matches. Detection order follows <c>zencodec</c>'s registry.
    /// </summary>
    public static string? TryDetect(ReadOnlySpan<byte> data)
    {
        if (data.Length >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF)
            return "image/jpeg";
        if (data.Length >= 8 && data[..8].SequenceEqual(PngSignature))
            return "image/png";
        if (data.Length >= 6 && data[0] == (byte)'G' && data[1] == (byte)'I' && data[2] == (byte)'F'
            && data[3] == (byte)'8' && (data[4] == (byte)'7' || data[4] == (byte)'9') && data[5] == (byte)'a')
            return "image/gif";
        if (data.Length >= 12 && data[0] == (byte)'R' && data[1] == (byte)'I' && data[2] == (byte)'F' && data[3] == (byte)'F'
            && data[8] == (byte)'W' && data[9] == (byte)'E' && data[10] == (byte)'B' && data[11] == (byte)'P')
            return "image/webp";
        if (MatchesFtyp(data, AvifBrands))
            return "image/avif";
        if ((data.Length >= 2 && data[0] == 0xFF && data[1] == 0x0A)
            || (data.Length >= 12 && data[..12].SequenceEqual(JxlContainerSignature)))
            return "image/jxl";
        if (MatchesFtyp(data, HeicBrands))
            return "image/heic";
        if (data.Length >= 2 && data[0] == (byte)'B' && data[1] == (byte)'M')
            return "image/bmp";
        if (data.Length >= 4
            && ((data[0] == (byte)'I' && data[1] == (byte)'I' && data[2] == 42 && data[3] == 0)
                || (data[0] == (byte)'M' && data[1] == (byte)'M' && data[2] == 0 && data[3] == 42)))
            return "image/tiff";
        if (data.Length >= 6 && data[0] == 0 && data[1] == 0 && (data[2] == 1 || data[2] == 2) && data[3] == 0
            && BinaryPrimitives.ReadUInt16LittleEndian(data.Slice(4, 2)) != 0)
            return "image/x-icon";
        return null;
    }

    /// <summary>
    /// Read the first output's MIME type from a <c>v2/execute</c> response
    /// (<c>{"data":{"outputs":[{"mime":"image/avif",...}]}}</c>), or <c>null</c> when absent.
    /// </summary>
    public static string? FromV2ExecuteResponse(string? responseJson)
    {
        if (string.IsNullOrEmpty(responseJson))
        {
            return null;
        }
        try
        {
            using JsonDocument doc = JsonDocument.Parse(responseJson);
            JsonElement root = doc.RootElement;
            if (root.ValueKind == JsonValueKind.Object
                && root.TryGetProperty("data", out JsonElement data)
                && data.ValueKind == JsonValueKind.Object)
            {
                root = data;
            }
            if (root.ValueKind == JsonValueKind.Object
                && root.TryGetProperty("outputs", out JsonElement outputs)
                && outputs.ValueKind == JsonValueKind.Array
                && outputs.GetArrayLength() > 0
                && outputs[0].ValueKind == JsonValueKind.Object
                && outputs[0].TryGetProperty("mime", out JsonElement mime)
                && mime.ValueKind == JsonValueKind.String)
            {
                string? m = mime.GetString();
                return string.IsNullOrWhiteSpace(m) ? null : m;
            }
        }
        catch (JsonException)
        {
        }
        return null;
    }

    private static bool MatchesFtyp(ReadOnlySpan<byte> data, string[] brands)
    {
        if (data.Length < 12 || data[4] != (byte)'f' || data[5] != (byte)'t' || data[6] != (byte)'y' || data[7] != (byte)'p')
        {
            return false;
        }
        uint size = BinaryPrimitives.ReadUInt32BigEndian(data);
        int majorStart;
        ulong end;
        switch (size)
        {
            case 0:
                majorStart = 8;
                end = (ulong)data.Length;
                break;
            case 1:
                if (data.Length < 16)
                {
                    return false;
                }
                majorStart = 16;
                end = BinaryPrimitives.ReadUInt64BigEndian(data.Slice(8, 8));
                break;
            default:
                majorStart = 8;
                end = size;
                break;
        }
        int compatibleStart = majorStart + 8;
        if (end < (ulong)compatibleStart || (size != 0 && end % 4 != 0) || data.Length < majorStart + 4)
        {
            return false;
        }
        ReadOnlySpan<byte> major = data.Slice(majorStart, 4);
        if (BrandIn(major, brands))
        {
            return true;
        }
        if (!(BrandIs(major, "mif1") || BrandIs(major, "msf1")))
        {
            return false;
        }
        int limit = (int)Math.Min(end, (ulong)data.Length);
        for (int i = compatibleStart; i + 4 <= limit; i += 4)
        {
            if (BrandIn(data.Slice(i, 4), brands))
            {
                return true;
            }
        }
        return false;
    }

    private static bool BrandIn(ReadOnlySpan<byte> code, string[] brands)
    {
        foreach (string b in brands)
        {
            if (BrandIs(code, b))
            {
                return true;
            }
        }
        return false;
    }

    private static bool BrandIs(ReadOnlySpan<byte> code, string brand) =>
        code.Length == 4 && code[0] == brand[0] && code[1] == brand[1] && code[2] == brand[2] && code[3] == brand[3];
}
