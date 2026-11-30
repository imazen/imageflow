using System;
using System.Collections.Generic;
using System.Globalization;
using System.Text;

namespace Imageflow.Media;

/// <summary>
/// Helpers for serving canonical <c>"format":"auto"</c> renders negotiated from an HTTP
/// <c>Accept</c> header through <see cref="RealtimeUpgradeCoordinator"/>.
/// </summary>
/// <remarks>
/// <para>
/// The realtime and background renders use the same canonical request and differ only in
/// <c>"effort"</c>. With an allow list such as <c>["avif","jxl","webp","jpeg","png"]</c>, the engine
/// picks a cheap encoder at <c>"effort":"fast"</c> (WebP, else JPEG/PNG) and the list's
/// high-compression head at <c>"effort":"thorough"</c> (AVIF/JXL), so the served Content-Type
/// switches when the background upgrade lands.
/// </para>
/// <para>
/// The cache key must vary with the negotiated allow list (append <see cref="VariantKey"/>), and
/// responses must carry <c>Vary: Accept</c> (see <see cref="UpgradeServeResult.Vary"/>).
/// </para>
/// </remarks>
public static class AutoFormatNegotiation
{
    /// <summary>
    /// Allowed formats for <c>"format":"auto"</c> given an <c>Accept</c> header, in preference order:
    /// <c>avif</c>, <c>jxl</c> and <c>webp</c> only when the client lists their MIME type, then the
    /// universal fallbacks <c>jpeg</c> and <c>png</c>.
    /// </summary>
    public static IReadOnlyList<string> AllowedFormats(string? acceptHeader)
    {
        var list = new List<string>(5);
        if (AcceptsMime(acceptHeader, "image/avif")) list.Add("avif");
        if (AcceptsMime(acceptHeader, "image/jxl")) list.Add("jxl");
        if (AcceptsMime(acceptHeader, "image/webp")) list.Add("webp");
        list.Add("jpeg");
        list.Add("png");
        return list;
    }

    /// <summary>Cache-key suffix identifying a negotiated allow list (e.g. <c>"auto:avif,webp,jpeg,png"</c>).</summary>
    public static string VariantKey(IReadOnlyList<string> allow)
    {
        ArgumentNullException.ThrowIfNull(allow);
        return "auto:" + string.Join(",", allow);
    }

    /// <summary>
    /// Canonical <c>encode</c> step JSON for <c>"format":"auto"</c>, e.g.
    /// <c>{"encode":{"output":"out","format":"auto","allow":["webp","jpeg","png"],"effort":"fast","coding":{"calibrated_quality":80}}}</c>.
    /// </summary>
    /// <param name="output">Output slot name.</param>
    /// <param name="allow">Allowed formats in preference order (see <see cref="AllowedFormats"/>).</param>
    /// <param name="effort"><c>"fast"</c>, <c>"balanced"</c> or <c>"thorough"</c>.</param>
    /// <param name="calibratedQuality">Optional 1-100 calibrated quality.</param>
    public static string EncodeStepJson(string output, IReadOnlyList<string> allow, string effort, int? calibratedQuality = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(output);
        ArgumentNullException.ThrowIfNull(allow);
        if (allow.Count == 0)
        {
            throw new ArgumentException("format=auto requires at least one allowed format", nameof(allow));
        }
        if (effort is not ("fast" or "balanced" or "thorough"))
        {
            throw new ArgumentOutOfRangeException(nameof(effort), effort, "effort must be fast, balanced or thorough");
        }
        if (calibratedQuality is < 1 or > 100)
        {
            throw new ArgumentOutOfRangeException(nameof(calibratedQuality));
        }
        var sb = new StringBuilder(128);
        sb.Append("{\"encode\":{\"output\":");
        AppendJsonString(sb, output);
        sb.Append(",\"format\":\"auto\",\"allow\":[");
        for (int i = 0; i < allow.Count; i++)
        {
            if (i > 0) sb.Append(',');
            AppendJsonString(sb, allow[i]);
        }
        sb.Append("],\"effort\":\"").Append(effort).Append('"');
        if (calibratedQuality is int q)
        {
            sb.Append(",\"coding\":{\"calibrated_quality\":").Append(q.ToString(CultureInfo.InvariantCulture)).Append('}');
        }
        sb.Append("}}");
        return sb.ToString();
    }

    private static bool AcceptsMime(string? accept, string mime)
    {
        if (string.IsNullOrEmpty(accept))
        {
            return false;
        }
        foreach (string part in accept.Split(','))
        {
            string[] fields = part.Split(';');
            if (!fields[0].Trim().Equals(mime, StringComparison.OrdinalIgnoreCase))
            {
                continue;
            }
            bool rejected = false;
            for (int i = 1; i < fields.Length; i++)
            {
                string p = fields[i].Trim();
                if (p.StartsWith("q=", StringComparison.OrdinalIgnoreCase)
                    && double.TryParse(p.AsSpan(2), NumberStyles.Float, CultureInfo.InvariantCulture, out double qv)
                    && qv <= 0)
                {
                    rejected = true;
                }
            }
            if (!rejected)
            {
                return true;
            }
        }
        return false;
    }

    private static void AppendJsonString(StringBuilder sb, string value)
    {
        sb.Append('"');
        foreach (char c in value)
        {
            switch (c)
            {
                case '"': sb.Append("\\\""); break;
                case '\\': sb.Append("\\\\"); break;
                default:
                    if (c < 0x20)
                    {
                        sb.Append("\\u").Append(((int)c).ToString("x4", CultureInfo.InvariantCulture));
                    }
                    else
                    {
                        sb.Append(c);
                    }
                    break;
            }
        }
        sb.Append('"');
    }
}
