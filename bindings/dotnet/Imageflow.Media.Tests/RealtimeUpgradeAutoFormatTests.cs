using System;
using System.Buffers.Binary;
using System.IO;
using System.IO.Compression;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using Imageflow.Media;
using Xunit;
using Xunit.Abstractions;

namespace Imageflow.Media.Tests;

/// <summary>
/// End-to-end realtime (effort:fast) -> background (effort:thorough) upgrade over the native
/// library. Needs <c>libimageflow</c> built with zen-codecs + zen-media on the loader path; the
/// caller selects it with <c>--filter Category=Native</c> (or excludes it with
/// <c>Category!=Native</c>).
/// </summary>
[Trait("Category", "Native")]
public class RealtimeUpgradeAutoFormatTests
{
    private readonly ITestOutputHelper _out;

    public RealtimeUpgradeAutoFormatTests(ITestOutputHelper output) => _out = output;

    private static uint Crc32(ReadOnlySpan<byte> data)
    {
        uint crc = 0xFFFFFFFF;
        foreach (byte b in data)
        {
            crc ^= b;
            for (int k = 0; k < 8; k++)
            {
                crc = (crc & 1) != 0 ? (crc >> 1) ^ 0xEDB88320u : crc >> 1;
            }
        }
        return ~crc;
    }

    private static void Chunk(Stream s, string type, byte[] data)
    {
        Span<byte> u32 = stackalloc byte[4];
        BinaryPrimitives.WriteUInt32BigEndian(u32, (uint)data.Length);
        s.Write(u32);
        byte[] typed = new byte[4 + data.Length];
        Encoding.ASCII.GetBytes(type).CopyTo(typed, 0);
        data.CopyTo(typed, 4);
        s.Write(typed);
        BinaryPrimitives.WriteUInt32BigEndian(u32, Crc32(typed));
        s.Write(u32);
    }

    /// <summary>A photographic-ish RGB PNG (gradients + texture) so lossy codecs have real work.</summary>
    private static byte[] MakePng(int w, int h)
    {
        var raw = new MemoryStream();
        for (int y = 0; y < h; y++)
        {
            raw.WriteByte(0);
            for (int x = 0; x < w; x++)
            {
                raw.WriteByte((byte)((x * 3 + y) & 0xFF));
                raw.WriteByte((byte)((y * 5 + x * x / 7) & 0xFF));
                raw.WriteByte((byte)(((x ^ y) * 4) & 0xFF));
            }
        }
        var idat = new MemoryStream();
        using (var z = new ZLibStream(idat, CompressionLevel.Optimal, leaveOpen: true))
        {
            raw.Position = 0;
            raw.CopyTo(z);
        }
        var png = new MemoryStream();
        png.Write([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        byte[] ihdr = new byte[13];
        BinaryPrimitives.WriteUInt32BigEndian(ihdr.AsSpan(0), (uint)w);
        BinaryPrimitives.WriteUInt32BigEndian(ihdr.AsSpan(4), (uint)h);
        ihdr[8] = 8;
        ihdr[9] = 2;
        Chunk(png, "IHDR", ihdr);
        Chunk(png, "IDAT", idat.ToArray());
        Chunk(png, "IEND", []);
        return png.ToArray();
    }

    private static string Envelope(string encodeStep) =>
        "{\"inputs\":{\"in\":0},\"outputs\":{\"out\":1},\"pipeline\":{\"steps\":[{\"decode\":{\"input\":\"in\"}}," + encodeStep + "]}}";

    [Fact]
    public async Task FastWebpUpgradesToThoroughFormatWithMatchingContentTypeAcrossTiers()
    {
        byte[] source = MakePng(192, 128);
        string dir = Path.Combine(Path.GetTempPath(), "imageflow-rt-auto-" + Guid.NewGuid().ToString("N"));
        var allow = AutoFormatNegotiation.AllowedFormats("image/avif,image/webp,*/*");
        string key = "img/a.png?w=0&" + AutoFormatNegotiation.VariantKey(allow);
        string fastEnv = Envelope(AutoFormatNegotiation.EncodeStepJson("out", allow, "fast", 80));
        string thoroughEnv = Envelope(AutoFormatNegotiation.EncodeStepJson("out", allow, "thorough", 80));
        Task<byte[]> Fetch(CancellationToken _) => Task.FromResult(source);

        try
        {
            using var executor = new ImageflowServerExecutor(workerCount: 2);
            using var scheduler = new SmartEstimateScheduler(maxCpuSlots: 2);
            var options = new RealtimeUpgradeOptions { DiskCacheDirectory = dir, BackgroundWorkerCount = 1 };

            UpgradeServeResult optimal;
            using (var coord = new RealtimeUpgradeCoordinator(executor, scheduler, options))
            {
                // 1. Cold miss: realtime fast render, cheap format, short TTL, Vary: Accept.
                UpgradeServeResult rt = await coord.GetOrProcessAutoFormatAsync(key, fastEnv, thoroughEnv, Fetch);
                Assert.Equal(CompressionTier.Realtime, rt.Tier);
                Assert.Equal("image/webp", rt.ContentType);
                Assert.Equal(rt.ContentType, ImageContentType.Detect(rt.Data));
                Assert.Equal("Accept", rt.Vary);
                Assert.StartsWith("realtime", rt.OptimizationHeader);
                Assert.Equal(options.RealtimeCacheControl, rt.CacheControl);

                // 2. Background thorough upgrade completes.
                var deadline = DateTime.UtcNow.AddSeconds(120);
                while (coord.UpgradesCompleted < 1 && DateTime.UtcNow < deadline)
                {
                    await Task.Delay(50);
                }
                Assert.Equal(1, coord.UpgradesCompleted);

                // 3. Optimal L1 hit: immutable TTL, Content-Type and ETag of the optimal bytes.
                optimal = await coord.GetOrProcessAutoFormatAsync(key, fastEnv, thoroughEnv, Fetch);
                Assert.Equal(CompressionTier.Optimal, optimal.Tier);
                Assert.Equal("optimal", optimal.OptimizationHeader);
                Assert.Equal(options.OptimalCacheControl, optimal.CacheControl);
                Assert.Equal("Accept", optimal.Vary);
                Assert.Equal(optimal.ContentType, ImageContentType.Detect(optimal.Data));
                if (coord.UpgradesBytesSaved > 0)
                {
                    // Thorough render was smaller: the format switched.
                    Assert.Equal("image/avif", optimal.ContentType);
                    Assert.NotEqual(rt.ETag, optimal.ETag);
                    Assert.True(optimal.Data.Length < rt.Data.Length);
                }
                else
                {
                    // Size guard promoted the smaller fast render with its own Content-Type.
                    Assert.Equal("image/webp", optimal.ContentType);
                    Assert.Equal(rt.Data, optimal.Data);
                }
                _out.WriteLine($"fast {rt.ContentType} {rt.Data.Length} B -> optimal {optimal.ContentType} {optimal.Data.Length} B");
            }

            // 4. Restart: a new coordinator serves the optimal entry from the L2 disk cache with the
            //    same Content-Type (detected from the stored bytes) and ETag.
            using (var coord2 = new RealtimeUpgradeCoordinator(executor, scheduler, options))
            {
                UpgradeServeResult disk = await coord2.GetOrProcessAutoFormatAsync(key, fastEnv, thoroughEnv, Fetch);
                Assert.Equal(CompressionTier.Optimal, disk.Tier);
                Assert.True(disk.FromCache);
                Assert.Equal(optimal.ContentType, disk.ContentType);
                Assert.Equal(optimal.ETag, disk.ETag);
                Assert.Equal(optimal.Data, disk.Data);
            }
        }
        finally
        {
            if (Directory.Exists(dir))
            {
                Directory.Delete(dir, recursive: true);
            }
        }
    }

    [Fact]
    public async Task ExplicitFormatIgnoresEffort()
    {
        byte[] source = MakePng(64, 48);
        using var executor = new ImageflowServerExecutor(workerCount: 1);
        foreach (string effort in new[] { "fast", "thorough" })
        {
            string env = Envelope("{\"encode\":{\"output\":\"out\",\"format\":\"avif\",\"effort\":\"" + effort + "\"}}");
            using PinnedBufferLease lease = executor.BufferPool.RentCopy(source);
            V2ExecuteOutput result = await executor.ExecuteV2ZeroCopyWithInfoAsync(lease, env);
            Assert.Equal("image/avif", result.ContentType);
            Assert.Equal("image/avif", ImageContentType.Detect(result.Data));
        }
    }
}
