using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using System.Threading.Tasks;

namespace Imageflow.Media;

/// <summary>Working-set cache tier classified from header-probed resource estimates.</summary>
public enum WorkingSetTier
{
    /// <summary>Fits comfortably inside per-core L2 / small L3 slice (&lt;= 2 MiB working set).</summary>
    L2Resident = 0,
    /// <summary>Spans shared L3 cache (2 MiB .. 12 MiB working set).</summary>
    L3Resident = 1,
    /// <summary>Streams through DRAM (&gt; 12 MiB working set); throttled to avoid L2/L3 churn.</summary>
    DramStreaming = 2,
}

/// <summary>Scheduling priority lane.</summary>
public enum ComputeJobPriority
{
    /// <summary>Small L2-resident interactive foreground request (shortest-job-first).</summary>
    InteractiveFast = 0,
    /// <summary>Standard interactive foreground request.</summary>
    InteractiveNormal = 1,
    /// <summary>Heavy DRAM-streaming interactive foreground request.</summary>
    InteractiveHeavy = 2,
    /// <summary>Low-priority background advanced-compression upgrade (yields to foreground).</summary>
    BackgroundUpgrade = 3,
}

/// <summary>Compression tier of a cached rendition governing CDN cacheability.</summary>
public enum CompressionTier
{
    /// <summary>Fast realtime encode; CDN caching must stay short until background upgrade finishes.</summary>
    Realtime = 0,
    /// <summary>Advanced thorough compression complete (or fast encode proved already smallest); CDN immutable.</summary>
    Optimal = 1,
}

/// <summary>
/// Deadlock-free, estimate-based dual-budget priority scheduler reducing L2/L3 cache churn.
/// <para>
/// Schedules concurrent native jobs against TWO budgets:
/// 1) <see cref="MaxCpuSlots"/> (active worker concurrency), and
/// 2) <see cref="TotalCacheUnits"/> (weighted working-set units computed from
///    <see cref="V2EstimateSummary.EstimatedWorkingSetBytes"/>).
/// Small L2-resident thumbnails consume 1 cache unit and run at full core parallelism, while
/// large multi-megapixel jobs consume proportionally more cache units so they cannot thrash L2/L3
/// caches concurrently. Background upgrades only run when no interactive foreground work is queued
/// and spare cache/CPU headroom is available.
/// </para>
/// </summary>
public sealed class SmartEstimateScheduler : IDisposable
{
    public sealed class Permit : IDisposable
    {
        private readonly SmartEstimateScheduler _owner;
        private readonly int _cacheUnits;
        private int _released;

        internal Permit(SmartEstimateScheduler owner, int cacheUnits, WorkingSetTier tier, ComputeJobPriority priority)
        {
            _owner = owner;
            _cacheUnits = cacheUnits;
            Tier = tier;
            Priority = priority;
        }

        public WorkingSetTier Tier { get; }
        public ComputeJobPriority Priority { get; }
        public int CacheUnits => _cacheUnits;

        public void Dispose()
        {
            if (Interlocked.Exchange(ref _released, 1) == 0)
            {
                _owner.Release(_cacheUnits);
            }
        }
    }

    private sealed class Waiter
    {
        public required ComputeJobPriority Priority;
        public required WorkingSetTier Tier;
        public required int CacheUnits;
        public required long EnqueuedSeq;
        public required TaskCompletionSource<Permit> Tcs;
        public CancellationTokenRegistration CancelReg;
        public bool Removed;
    }

    private readonly object _gate = new();
    private readonly List<Waiter> _waiters = new();
    private int _usedCpu;
    private int _usedCache;
    private long _seq;
    private bool _disposed;

    public int MaxCpuSlots { get; }
    public int TotalCacheUnits { get; }
    public int MaxQueuedWaiters { get; }
    public long L2ResidentThresholdBytes { get; }
    public long L3ResidentThresholdBytes { get; }
    public int BackgroundMaxCacheUnits { get; }

    public SmartEstimateScheduler(
        int maxCpuSlots = 0,
        int totalCacheUnits = 0,
        int maxQueuedWaiters = 512,
        long l2ResidentThresholdBytes = 2L * 1024 * 1024,
        long l3ResidentThresholdBytes = 12L * 1024 * 1024)
    {
        MaxCpuSlots = maxCpuSlots > 0 ? maxCpuSlots : Math.Max(1, Environment.ProcessorCount);
        // Default: 2 cache units per CPU slot so L2-resident jobs (1 unit) run at full parallelism
        // while heavy DramStreaming jobs (4-8 units) automatically bound active working-set churn.
        TotalCacheUnits = totalCacheUnits > 0 ? Math.Max(totalCacheUnits, MaxCpuSlots) : MaxCpuSlots * 2;
        MaxQueuedWaiters = Math.Max(1, maxQueuedWaiters);
        L2ResidentThresholdBytes = Math.Max(64 * 1024, l2ResidentThresholdBytes);
        L3ResidentThresholdBytes = Math.Max(L2ResidentThresholdBytes + 1, l3ResidentThresholdBytes);
        // Reserve at least half of cache units for foreground bursts.
        BackgroundMaxCacheUnits = Math.Max(1, TotalCacheUnits / 2);
    }

    public (int UsedCpu, int UsedCache, int QueuedWaiters) Snapshot()
    {
        lock (_gate)
        {
            return (_usedCpu, _usedCache, _waiters.Count);
        }
    }

    /// <summary>Classify working-set bytes into a cache tier and deadlock-safe cache unit weight.</summary>
    public (WorkingSetTier Tier, int CacheUnits) Classify(long estimatedWorkingSetBytes)
    {
        long bytes = Math.Max(0, estimatedWorkingSetBytes);
        if (bytes <= L2ResidentThresholdBytes)
        {
            return (WorkingSetTier.L2Resident, 1);
        }
        if (bytes <= L3ResidentThresholdBytes)
        {
            int units = (int)Math.Clamp((bytes + L2ResidentThresholdBytes - 1) / L2ResidentThresholdBytes, 2, 4);
            return (WorkingSetTier.L3Resident, Math.Min(units, TotalCacheUnits));
        }
        int heavyUnits = (int)Math.Clamp((bytes + L2ResidentThresholdBytes - 1) / L2ResidentThresholdBytes, 4, 8);
        // Clamp to TotalCacheUnits so any single valid job is ALWAYS schedulable (deadlock-free).
        return (WorkingSetTier.DramStreaming, Math.Min(heavyUnits, TotalCacheUnits));
    }

    /// <summary>Acquire a dual-budget scheduling permit honoring priority, cache budget, and cancellation.</summary>
    public Task<Permit> AcquireAsync(
        long estimatedWorkingSetBytes,
        bool isBackgroundUpgrade = false,
        CancellationToken ct = default)
    {
        (WorkingSetTier tier, int units) = Classify(estimatedWorkingSetBytes);
        ComputeJobPriority priority = isBackgroundUpgrade
            ? ComputeJobPriority.BackgroundUpgrade
            : tier switch
            {
                WorkingSetTier.L2Resident => ComputeJobPriority.InteractiveFast,
                WorkingSetTier.L3Resident => ComputeJobPriority.InteractiveNormal,
                _ => ComputeJobPriority.InteractiveHeavy,
            };

        if (ct.IsCancellationRequested)
        {
            return Task.FromCanceled<Permit>(ct);
        }

        Waiter waiter;
        lock (_gate)
        {
            if (_disposed)
            {
                return Task.FromException<Permit>(new ObjectDisposedException(nameof(SmartEstimateScheduler)));
            }
            if (_waiters.Count == 0 && CanGrantLocked(priority, units))
            {
                _usedCpu++;
                _usedCache += units;
                return Task.FromResult(new Permit(this, units, tier, priority));
            }
            if (_waiters.Count >= MaxQueuedWaiters)
            {
                return Task.FromException<Permit>(new InvalidOperationException(
                    $"SmartEstimateScheduler queue exhausted ({_waiters.Count}/{MaxQueuedWaiters} waiters)."));
            }

            waiter = new Waiter
            {
                Priority = priority,
                Tier = tier,
                CacheUnits = units,
                EnqueuedSeq = ++_seq,
                Tcs = new TaskCompletionSource<Permit>(TaskCreationOptions.RunContinuationsAsynchronously),
            };
            _waiters.Add(waiter);
        }

        if (ct.CanBeCanceled)
        {
            waiter.CancelReg = ct.Register(
                static state =>
                {
                    var (sched, w, token) = ((SmartEstimateScheduler, Waiter, CancellationToken))state!;
                    sched.CancelWaiter(w, token);
                },
                (this, waiter, ct));
        }
        return waiter.Tcs.Task;
    }

    private bool CanGrantLocked(ComputeJobPriority priority, int units)
    {
        if (_usedCpu >= MaxCpuSlots)
        {
            return false;
        }
        if (priority == ComputeJobPriority.BackgroundUpgrade)
        {
            // Yield immediately if any interactive waiter is waiting OR background headroom is full.
            for (int i = 0; i < _waiters.Count; i++)
            {
                if (_waiters[i].Priority != ComputeJobPriority.BackgroundUpgrade)
                {
                    return false;
                }
            }
            return _usedCache + units <= BackgroundMaxCacheUnits;
        }
        // Always allow at least 1 interactive job when idle so a giant single job can never deadlock.
        return _usedCache + units <= TotalCacheUnits || _usedCpu == 0;
    }

    private void CancelWaiter(Waiter w, CancellationToken ct)
    {
        bool shouldCancel;
        lock (_gate)
        {
            if (w.Removed)
            {
                return;
            }
            w.Removed = true;
            _waiters.Remove(w);
            shouldCancel = true;
            DispatchLocked();
        }
        if (shouldCancel)
        {
            w.CancelReg.Dispose();
            w.Tcs.TrySetCanceled(ct);
        }
    }

    private void Release(int cacheUnits)
    {
        List<(Waiter Waiter, Permit Permit)>? granted = null;
        lock (_gate)
        {
            _usedCpu--;
            _usedCache -= cacheUnits;
            granted = CollectGrantsLocked();
        }
        CompleteGrants(granted);
    }

    private void DispatchLocked()
    {
        // Used when a waiter is cancelled; caller already holds _gate.
        List<(Waiter Waiter, Permit Permit)>? granted = CollectGrantsLocked();
        if (granted is not null)
        {
            // Complete asynchronously outside lock via TaskCreationOptions.RunContinuationsAsynchronously.
            foreach (var (w, p) in granted)
            {
                w.CancelReg.Dispose();
                if (!w.Tcs.TrySetResult(p))
                {
                    p.Dispose();
                }
            }
        }
    }

    private List<(Waiter Waiter, Permit Permit)>? CollectGrantsLocked()
    {
        List<(Waiter, Permit)>? granted = null;
        while (_waiters.Count > 0 && _usedCpu < MaxCpuSlots)
        {
            int bestIdx = -1;
            for (int i = 0; i < _waiters.Count; i++)
            {
                Waiter cand = _waiters[i];
                if (!CanGrantLocked(cand.Priority, cand.CacheUnits))
                {
                    continue;
                }
                if (bestIdx < 0)
                {
                    bestIdx = i;
                    continue;
                }
                Waiter best = _waiters[bestIdx];
                // Anti-starvation aging: if an interactive waiter has waited > 32 completions
                // behind newer arrivals, promote it ahead of same-class bursts.
                bool candAged = cand.Priority != ComputeJobPriority.BackgroundUpgrade
                    && (best.EnqueuedSeq - cand.EnqueuedSeq) > 32;
                bool bestAged = best.Priority != ComputeJobPriority.BackgroundUpgrade
                    && (cand.EnqueuedSeq - best.EnqueuedSeq) > 32;
                if (candAged && !bestAged)
                {
                    bestIdx = i;
                }
                else if (cand.Priority < best.Priority
                    || (cand.Priority == best.Priority && cand.EnqueuedSeq < best.EnqueuedSeq))
                {
                    bestIdx = i;
                }
            }
            if (bestIdx < 0)
            {
                break;
            }
            Waiter chosen = _waiters[bestIdx];
            chosen.Removed = true;
            _waiters.RemoveAt(bestIdx);
            _usedCpu++;
            _usedCache += chosen.CacheUnits;
            granted ??= new List<(Waiter, Permit)>(2);
            granted.Add((chosen, new Permit(this, chosen.CacheUnits, chosen.Tier, chosen.Priority)));
        }
        return granted;
    }

    private static void CompleteGrants(List<(Waiter Waiter, Permit Permit)>? granted)
    {
        if (granted is null)
        {
            return;
        }
        foreach (var (w, p) in granted)
        {
            w.CancelReg.Dispose();
            if (!w.Tcs.TrySetResult(p))
            {
                p.Dispose();
            }
        }
    }

    public void Dispose()
    {
        List<Waiter> toAbort;
        lock (_gate)
        {
            if (_disposed)
            {
                return;
            }
            _disposed = true;
            toAbort = new List<Waiter>(_waiters);
            foreach (Waiter w in _waiters)
            {
                w.Removed = true;
            }
            _waiters.Clear();
        }
        var ex = new ObjectDisposedException(nameof(SmartEstimateScheduler));
        foreach (Waiter w in toAbort)
        {
            w.CancelReg.Dispose();
            w.Tcs.TrySetException(ex);
        }
    }
}

/// <summary>
/// Thread-safe, crash-safe L2 disk cache with atomic temp-file rename writes, bounded byte budget,
/// and safe explicit invalidation (used for fast-mode encode persistence and worker invalidation).
/// </summary>
public sealed class AtomicDiskCache
{
    private readonly string _rootDir;
    private readonly long _maxBytes;
    private readonly ConcurrentDictionary<string, long> _trackedSizes = new(StringComparer.Ordinal);
    private readonly ConcurrentQueue<string> _fifo = new();
    private long _totalBytes;

    public string RootDirectory => _rootDir;
    public long TotalTrackedBytes => Volatile.Read(ref _totalBytes);

    public AtomicDiskCache(string rootDirectory, long maxBytes = 512L * 1024 * 1024)
    {
        if (string.IsNullOrWhiteSpace(rootDirectory))
        {
            throw new ArgumentException("rootDirectory must be non-empty.", nameof(rootDirectory));
        }
        if (maxBytes <= 0)
        {
            throw new ArgumentOutOfRangeException(nameof(maxBytes), maxBytes, "maxBytes must be positive.");
        }
        _rootDir = rootDirectory;
        _maxBytes = maxBytes;
        Directory.CreateDirectory(_rootDir);
    }

    public string GetPathForKey(string key)
    {
        Span<byte> hash = stackalloc byte[32];
        SHA256.HashData(Encoding.UTF8.GetBytes(key), hash);
        string hex = FormatLowerHex(hash);
        return Path.Combine(_rootDir, hex[..2], hex[2..4], hex + ".blob");
    }

    internal static string FormatLowerHex(ReadOnlySpan<byte> bytes)
    {
        const string Hex = "0123456789abcdef";
        int charLen = bytes.Length * 2;
        Span<char> dst = charLen <= 64 ? stackalloc char[charLen] : new char[charLen];
        for (int i = 0; i < bytes.Length; i++)
        {
            byte b = bytes[i];
            dst[i * 2] = Hex[b >> 4];
            dst[i * 2 + 1] = Hex[b & 0x0F];
        }
        return new string(dst);
    }

    public bool TryRead(string key, out byte[]? data)
    {
        string path = GetPathForKey(key);
        try
        {
            if (File.Exists(path))
            {
                data = File.ReadAllBytes(path);
                return true;
            }
        }
        catch (IOException)
        {
            // Concurrent invalidation/eviction raced read — treat cleanly as miss.
        }
        catch (UnauthorizedAccessException)
        {
        }
        data = null;
        return false;
    }

    public bool TryWrite(string key, ReadOnlySpan<byte> data)
    {
        if (data.Length > _maxBytes)
        {
            return false;
        }
        string dest = GetPathForKey(key);
        string dir = Path.GetDirectoryName(dest)!;
        string tmp = dest + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            Directory.CreateDirectory(dir);
            using (var fs = new FileStream(tmp, FileMode.CreateNew, FileAccess.Write, FileShare.None, 64 * 1024))
            {
                fs.Write(data);
            }
            File.Move(tmp, dest, overwrite: true);
        }
        catch (IOException)
        {
            TryDeleteQuiet(tmp);
            return false;
        }

        long newSize = data.Length;
        long prevSize = 0;
        bool existed = false;
        _trackedSizes.AddOrUpdate(
            key,
            _ =>
            {
                existed = false;
                prevSize = 0;
                return newSize;
            },
            (_, prev) =>
            {
                existed = true;
                prevSize = prev;
                return newSize;
            });
        if (!existed)
        {
            _fifo.Enqueue(key);
        }
        long delta = existed ? newSize - prevSize : newSize;
        long current = Interlocked.Add(ref _totalBytes, delta);
        EvictToBudget(current, excludeKey: key);
        return true;
    }

    public bool Invalidate(string key)
    {
        string dest = GetPathForKey(key);
        bool existed = false;
        if (_trackedSizes.TryRemove(key, out long prev))
        {
            Interlocked.Add(ref _totalBytes, -prev);
            existed = true;
        }
        try
        {
            if (File.Exists(dest))
            {
                File.Delete(dest);
                existed = true;
            }
        }
        catch (IOException)
        {
        }
        return existed;
    }

    private void EvictToBudget(long current, string excludeKey)
    {
        int guard = 0;
        while (current > _maxBytes && guard++ < 64 && _fifo.TryDequeue(out string? victim))
        {
            if (string.Equals(victim, excludeKey, StringComparison.Ordinal))
            {
                _fifo.Enqueue(victim);
                continue;
            }
            if (_trackedSizes.TryRemove(victim, out long sz))
            {
                current = Interlocked.Add(ref _totalBytes, -sz);
                TryDeleteQuiet(GetPathForKey(victim));
            }
        }
    }

    private static void TryDeleteQuiet(string path)
    {
        try
        {
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
        catch (IOException)
        {
        }
    }
}

/// <summary>Configuration for C# realtime encoding, disk-cached fast renders, and background compression upgrades.</summary>
public sealed class RealtimeUpgradeOptions
{
    public required string DiskCacheDirectory { get; init; }
    public long MaxMemoryCacheBytes { get; init; } = 256L * 1024 * 1024;
    public long MaxDiskCacheBytes { get; init; } = 1024L * 1024 * 1024;
    public int MaxQueuedUpgrades { get; init; } = 2048;
    public long MaxQueuedSourceBytes { get; init; } = 64L * 1024 * 1024;
    public int BackgroundWorkerCount { get; init; } = Math.Clamp(Environment.ProcessorCount / 4, 1, 4);
    public TimeSpan FailureCooldown { get; init; } = TimeSpan.FromMinutes(5);
    public string RealtimeCacheControl { get; init; } = "public, max-age=30, s-maxage=15, stale-while-revalidate=30";
    public string OptimalCacheControl { get; init; } = "public, max-age=31536000, immutable";
}

/// <summary>Served image payload with CDN cacheability &amp; optimization tier headers.</summary>
public sealed record UpgradeServeResult(
    byte[] Data,
    string ContentType,
    string ETag,
    CompressionTier Tier,
    string CacheControl,
    string OptimizationHeader,
    bool FromCache)
{
    /// <summary>
    /// <c>Vary</c> header value the response must carry, or <c>null</c>. Results from
    /// <see cref="RealtimeUpgradeCoordinator.GetOrProcessAutoFormatAsync"/> set <c>"Accept"</c>: the
    /// payload's format was negotiated from the request's <c>Accept</c> header.
    /// </summary>
    public string? Vary { get; init; }
}

/// <summary>
/// Production C# coordinator implementing:
/// 1) Immediate fast-mode (<c>"effort":"fast"</c>) encoding persisted to BOTH L1 memory and L2 disk cache
///    under a dedicated realtime variant key, served with short CDN <c>Cache-Control</c>;
/// 2) Estimate-based L2-cache-aware scheduling via <see cref="SmartEstimateScheduler"/>;
/// 3) Deduplicated bounded background upgrade workers re-encoding at <c>"effort":"thorough"</c>,
///    atomically promoting to the optimal key in L1 + L2 disk cache, and invalidating the fast-mode
///    disk &amp; memory entry upon completion to unlock immutable CDN caching.
/// </summary>
public sealed class RealtimeUpgradeCoordinator : IDisposable
{
    private sealed record MemEntry(byte[] Data, string ContentType, string ETag, CompressionTier Tier);

    private sealed class UpgradeWorkItem
    {
        public required string OptimalKey;
        public required string FastKey;
        public required string ThoroughEnvelopeJson;
        public required Func<CancellationToken, Task<byte[]>> SourceFetcher;
        public byte[]? RetainedSourceBytes;
        public required int RealtimeEncodedLength;
        public required byte[] RealtimeEncodedBytes;
        public required string ContentType;
    }

    private readonly ImageflowServerExecutor _executor;
    private readonly SmartEstimateScheduler _scheduler;
    private readonly AtomicDiskCache _diskCache;
    private readonly RealtimeUpgradeOptions _options;
    private readonly ConcurrentDictionary<string, MemEntry> _memCache = new(StringComparer.Ordinal);
    private readonly ConcurrentQueue<string> _memFifo = new();
    private long _memBytes;

    // Deduplication & poison-pill cooldown table for background upgrades.
    private readonly ConcurrentDictionary<string, long> _upgradeState = new(StringComparer.Ordinal);
    private readonly ConcurrentQueue<UpgradeWorkItem> _upgradeQueue = new();
    private readonly SemaphoreSlim _upgradeSignal = new(0);
    private readonly CancellationTokenSource _shutdownCts = new();
    private readonly Task[] _workers;
    private int _queuedUpgrades;
    private long _queuedSourceBytes;
    private long _upgradesCompleted;
    private long _upgradesBytesSaved;
    private long _upgradesDroppedFull;
    private int _disposed;

    private const long StateQueued = -1;
    private const long StateInFlight = -2;
    private const long StateCompleted = -3;

    public long UpgradesCompleted => Volatile.Read(ref _upgradesCompleted);
    public long UpgradesBytesSaved => Volatile.Read(ref _upgradesBytesSaved);
    public long UpgradesDroppedFull => Volatile.Read(ref _upgradesDroppedFull);
    public AtomicDiskCache DiskCache => _diskCache;
    public SmartEstimateScheduler Scheduler => _scheduler;

    public RealtimeUpgradeCoordinator(
        ImageflowServerExecutor executor,
        SmartEstimateScheduler scheduler,
        RealtimeUpgradeOptions options)
    {
        _executor = executor ?? throw new ArgumentNullException(nameof(executor));
        _scheduler = scheduler ?? throw new ArgumentNullException(nameof(scheduler));
        _options = options ?? throw new ArgumentNullException(nameof(options));
        _diskCache = new AtomicDiskCache(options.DiskCacheDirectory, options.MaxDiskCacheBytes);

        int workerCount = Math.Max(1, options.BackgroundWorkerCount);
        _workers = new Task[workerCount];
        for (int i = 0; i < workerCount; i++)
        {
            _workers[i] = Task.Run(BackgroundWorkerLoopAsync);
        }
    }

    public static string FastVariantKey(string optimalKey) => "rt::" + optimalKey;

    /// <summary>
    /// Serve an image using two-tier realtime + background-upgrade caching.
    /// </summary>
    public async Task<UpgradeServeResult> GetOrProcessAsync(
        string optimalKey,
        string fastEnvelopeJson,
        string thoroughEnvelopeJson,
        Func<CancellationToken, Task<byte[]>> fetchSourceAsync,
        CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentException.ThrowIfNullOrWhiteSpace(optimalKey);
        ArgumentException.ThrowIfNullOrWhiteSpace(fastEnvelopeJson);
        ArgumentException.ThrowIfNullOrWhiteSpace(thoroughEnvelopeJson);
        ArgumentNullException.ThrowIfNull(fetchSourceAsync);

        string fastKey = FastVariantKey(optimalKey);

        // 1. Optimal L1 hit -> immutable CDN caching!
        if (_memCache.TryGetValue(optimalKey, out MemEntry? optMem))
        {
            return new UpgradeServeResult(
                optMem.Data, optMem.ContentType, optMem.ETag,
                CompressionTier.Optimal, _options.OptimalCacheControl, "optimal", FromCache: true);
        }

        // 2. Optimal L2 disk hit -> promote to L1 and serve with immutable CDN caching!
        if (_diskCache.TryRead(optimalKey, out byte[]? optDisk) && optDisk is not null)
        {
            string ctStr = DetectContentType(optDisk);
            string etag = ComputeEtag(optDisk);
            PutMemory(optimalKey, new MemEntry(optDisk, ctStr, etag, CompressionTier.Optimal));
            return new UpgradeServeResult(
                optDisk, ctStr, etag,
                CompressionTier.Optimal, _options.OptimalCacheControl, "optimal", FromCache: true);
        }

        // 3. Fast-mode L1 or L2 disk hit -> serve with SHORT CDN TTL & ensure background upgrade is queued!
        if (_memCache.TryGetValue(fastKey, out MemEntry? fastMem))
        {
            bool queued = TryEnqueueUpgrade(
                optimalKey, fastKey, thoroughEnvelopeJson, fetchSourceAsync,
                retainedSource: null, fastMem.Data, fastMem.ContentType);
            return new UpgradeServeResult(
                fastMem.Data, fastMem.ContentType, fastMem.ETag,
                CompressionTier.Realtime, _options.RealtimeCacheControl,
                queued ? "realtime; upgrade=queued" : "realtime", FromCache: true);
        }

        if (_diskCache.TryRead(fastKey, out byte[]? fastDisk) && fastDisk is not null)
        {
            string ctStr = DetectContentType(fastDisk);
            string etag = ComputeEtag(fastDisk);
            PutMemory(fastKey, new MemEntry(fastDisk, ctStr, etag, CompressionTier.Realtime));
            bool queued = TryEnqueueUpgrade(
                optimalKey, fastKey, thoroughEnvelopeJson, fetchSourceAsync,
                retainedSource: null, fastDisk, ctStr);
            return new UpgradeServeResult(
                fastDisk, ctStr, etag,
                CompressionTier.Realtime, _options.RealtimeCacheControl,
                queued ? "realtime; upgrade=queued" : "realtime", FromCache: true);
        }

        // 4. Cold miss -> fetch source, estimate working set, schedule interactive fast-mode encode!
        byte[] sourceBytes = await fetchSourceAsync(ct).ConfigureAwait(false);
        long workingSetEst = await EstimateWorkingSetAsync(sourceBytes, fastEnvelopeJson, ct).ConfigureAwait(false);

        V2ExecuteOutput fastOut;
        using (SmartEstimateScheduler.Permit _ = await _scheduler
            .AcquireAsync(workingSetEst, isBackgroundUpgrade: false, ct)
            .ConfigureAwait(false))
        {
            using PinnedBufferLease lease = _executor.BufferPool.RentCopy(sourceBytes);
            fastOut = await _executor.ExecuteV2ZeroCopyWithInfoAsync(lease, fastEnvelopeJson, ct).ConfigureAwait(false);
        }

        byte[] fastBytes = fastOut.Data;
        // Authoritative MIME from the v2/execute response: with "format":"auto" the fast render's
        // format is chosen by the engine, so the request alone cannot say what came out.
        string outCt = fastOut.ContentType;
        string outEtag = ComputeEtag(fastBytes);
        // Persist fast-mode encode to BOTH L1 memory and L2 disk cache under `fastKey`.
        PutMemory(fastKey, new MemEntry(fastBytes, outCt, outEtag, CompressionTier.Realtime));
        _diskCache.TryWrite(fastKey, fastBytes);

        // Retain source bytes in queue only if within bounded memory budget (prevents OOM under burst).
        byte[]? retained = TryReserveSourceBytes(sourceBytes);
        bool enqueued = TryEnqueueUpgrade(
            optimalKey, fastKey, thoroughEnvelopeJson, fetchSourceAsync,
            retained, fastBytes, outCt);
        if (!enqueued && retained is not null)
        {
            Interlocked.Add(ref _queuedSourceBytes, -retained.Length);
        }

        return new UpgradeServeResult(
            fastBytes, outCt, outEtag,
            CompressionTier.Realtime, _options.RealtimeCacheControl,
            enqueued ? "realtime; upgrade=queued" : "realtime", FromCache: false);
    }

    /// <summary>
    /// <see cref="GetOrProcessAsync"/> for <c>"format":"auto"</c> renders negotiated from the
    /// request's <c>Accept</c> header (see <see cref="AutoFormatNegotiation"/>).
    /// </summary>
    /// <remarks>
    /// <paramref name="fastEnvelopeJson"/> and <paramref name="thoroughEnvelopeJson"/> should be the same
    /// canonical request with <c>"effort":"fast"</c> and <c>"effort":"thorough"</c>; the realtime render is
    /// then typically WebP/JPEG and the upgrade AVIF/JXL. Every tier keeps the Content-Type and ETag of
    /// its own bytes, and when the thorough render is not smaller, the fast render is promoted with
    /// its own Content-Type. <paramref name="optimalKey"/> must include the negotiated allow list
    /// (<see cref="AutoFormatNegotiation.VariantKey"/>). Every result carries <c>Vary = "Accept"</c>.
    /// </remarks>
    public async Task<UpgradeServeResult> GetOrProcessAutoFormatAsync(
        string optimalKey,
        string fastEnvelopeJson,
        string thoroughEnvelopeJson,
        Func<CancellationToken, Task<byte[]>> fetchSourceAsync,
        CancellationToken ct = default)
    {
        UpgradeServeResult r = await GetOrProcessAsync(
                optimalKey, fastEnvelopeJson, thoroughEnvelopeJson, fetchSourceAsync, ct)
            .ConfigureAwait(false);
        return r with { Vary = "Accept" };
    }

    private byte[]? TryReserveSourceBytes(byte[] sourceBytes)
    {
        long after = Interlocked.Add(ref _queuedSourceBytes, sourceBytes.Length);
        if (after <= _options.MaxQueuedSourceBytes)
        {
            return sourceBytes;
        }
        Interlocked.Add(ref _queuedSourceBytes, -sourceBytes.Length);
        return null;
    }

    private bool TryEnqueueUpgrade(
        string optimalKey,
        string fastKey,
        string thoroughEnvelopeJson,
        Func<CancellationToken, Task<byte[]>> sourceFetcher,
        byte[]? retainedSource,
        byte[] realtimeBytes,
        string contentType)
    {
        if (Volatile.Read(ref _disposed) != 0)
        {
            return false;
        }
        long nowTicks = DateTime.UtcNow.Ticks;
        if (_upgradeState.TryGetValue(optimalKey, out long state))
        {
            if (state == StateQueued || state == StateInFlight || state == StateCompleted)
            {
                return state != StateCompleted;
            }
            if (state > nowTicks)
            {
                // Still inside poison-pill failure cooldown.
                return false;
            }
            if (!_upgradeState.TryUpdate(optimalKey, StateQueued, state))
            {
                return false;
            }
        }
        else if (!_upgradeState.TryAdd(optimalKey, StateQueued))
        {
            return false;
        }

        if (Interlocked.Increment(ref _queuedUpgrades) > _options.MaxQueuedUpgrades)
        {
            Interlocked.Decrement(ref _queuedUpgrades);
            Interlocked.Increment(ref _upgradesDroppedFull);
            _upgradeState.TryRemove(optimalKey, out _);
            return false;
        }

        _upgradeQueue.Enqueue(new UpgradeWorkItem
        {
            OptimalKey = optimalKey,
            FastKey = fastKey,
            ThoroughEnvelopeJson = thoroughEnvelopeJson,
            SourceFetcher = sourceFetcher,
            RetainedSourceBytes = retainedSource,
            RealtimeEncodedLength = realtimeBytes.Length,
            RealtimeEncodedBytes = realtimeBytes,
            ContentType = contentType,
        });
        _upgradeSignal.Release();
        return true;
    }

    private async Task BackgroundWorkerLoopAsync()
    {
        CancellationToken stop = _shutdownCts.Token;
        while (!stop.IsCancellationRequested)
        {
            try
            {
                await _upgradeSignal.WaitAsync(stop).ConfigureAwait(false);
            }
            catch (OperationCanceledException)
            {
                break;
            }
            if (!_upgradeQueue.TryDequeue(out UpgradeWorkItem? item))
            {
                continue;
            }
            Interlocked.Decrement(ref _queuedUpgrades);
            byte[]? retained = item.RetainedSourceBytes;
            item.RetainedSourceBytes = null;
            if (retained is not null)
            {
                Interlocked.Add(ref _queuedSourceBytes, -retained.Length);
            }

            _upgradeState[item.OptimalKey] = StateInFlight;
            try
            {
                byte[] source = retained ?? await item.SourceFetcher(stop).ConfigureAwait(false);
                long estWorkingSet = await EstimateWorkingSetAsync(source, item.ThoroughEnvelopeJson, stop)
                    .ConfigureAwait(false);

                V2ExecuteOutput thoroughOut;
                using (SmartEstimateScheduler.Permit _ = await _scheduler
                    .AcquireAsync(estWorkingSet, isBackgroundUpgrade: true, stop)
                    .ConfigureAwait(false))
                {
                    using PinnedBufferLease lease = _executor.BufferPool.RentCopy(source);
                    thoroughOut = await _executor
                        .ExecuteV2ZeroCopyWithInfoAsync(lease, item.ThoroughEnvelopeJson, stop)
                        .ConfigureAwait(false);
                }
                byte[] thoroughBytes = thoroughOut.Data;

                // Never regress size: keep thorough bytes if smaller, else promote fast bytes as Optimal.
                // The two renders may be different formats (format=auto: fast WebP/JPEG vs thorough
                // AVIF/JXL), so the winner's Content-Type always comes from the winner's own render;
                // promoting the smaller fast render keeps its fast-format Content-Type and gets an
                // ETag computed from those bytes.
                bool thoroughWins = thoroughBytes.Length < item.RealtimeEncodedLength;
                byte[] winningBytes = thoroughWins ? thoroughBytes : item.RealtimeEncodedBytes;
                if (thoroughWins)
                {
                    Interlocked.Add(ref _upgradesBytesSaved, item.RealtimeEncodedLength - thoroughBytes.Length);
                }

                string winCt = thoroughWins ? thoroughOut.ContentType : item.ContentType;
                string winEtag = ComputeEtag(winningBytes);

                // Commit Optimal BEFORE invalidating Fast so concurrent readers NEVER see a miss window!
                _diskCache.TryWrite(item.OptimalKey, winningBytes);
                PutMemory(item.OptimalKey, new MemEntry(winningBytes, winCt, winEtag, CompressionTier.Optimal));

                // Invalidate fast-mode rendition from BOTH L1 memory and L2 disk cache!
                _memCache.TryRemove(item.FastKey, out _);
                _diskCache.Invalidate(item.FastKey);

                _upgradeState[item.OptimalKey] = StateCompleted;
                Interlocked.Increment(ref _upgradesCompleted);
            }
            catch (OperationCanceledException) when (stop.IsCancellationRequested)
            {
                _upgradeState.TryRemove(item.OptimalKey, out _);
                break;
            }
            catch
            {
                // Record failure cooldown so poison inputs don't loop infinitely; keep valid fast-mode entry intact.
                _upgradeState[item.OptimalKey] = DateTime.UtcNow.Add(_options.FailureCooldown).Ticks;
            }
        }
    }

    private async Task<long> EstimateWorkingSetAsync(byte[] sourceBytes, string envelopeJson, CancellationToken ct)
    {
        try
        {
            int headerLen = Math.Min(sourceBytes.Length, 64 * 1024);
            V2EstimateSummary est = await _executor
                .EstimateV2Async(sourceBytes.AsMemory(0, headerLen), envelopeJson, ct)
                .ConfigureAwait(false);
            if (est.EstimatedWorkingSetBytes is > 0)
            {
                return est.EstimatedWorkingSetBytes.Value;
            }
        }
        catch (OperationCanceledException)
        {
            throw;
        }
        catch
        {
            // Fall back to conservative compressed-ratio heuristic if header estimate fails.
        }
        return (long)sourceBytes.Length * 12L;
    }

    private void PutMemory(string key, MemEntry entry)
    {
        if (entry.Data.Length > _options.MaxMemoryCacheBytes)
        {
            return;
        }
        bool added = !_memCache.ContainsKey(key);
        MemEntry? prev = null;
        _memCache.AddOrUpdate(key, entry, (_, old) => { prev = old; return entry; });
        if (added)
        {
            _memFifo.Enqueue(key);
        }
        long delta = entry.Data.Length - (prev?.Data.Length ?? 0);
        long total = Interlocked.Add(ref _memBytes, delta);
        while (total > _options.MaxMemoryCacheBytes && _memFifo.TryDequeue(out string? oldKey))
        {
            if (_memCache.TryRemove(oldKey, out MemEntry? removed))
            {
                total = Interlocked.Add(ref _memBytes, -removed.Data.Length);
            }
        }
    }

    private static string ComputeEtag(byte[] bytes)
    {
        Span<byte> hash = stackalloc byte[32];
        SHA256.HashData(bytes, hash);
        return $"\"{AtomicDiskCache.FormatLowerHex(hash[..16])}\"";
    }

    // Disk-cache entries store raw bytes only, so their Content-Type is recovered from the
    // payload signature (accurate for AVIF vs HEIC vs MP4 brands, JXL codestream + container, ...).
    private static string DetectContentType(byte[] data) => ImageContentType.Detect(data);

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        _shutdownCts.Cancel();
        try
        {
            Task.WaitAll(_workers, TimeSpan.FromSeconds(5));
        }
        catch (AggregateException)
        {
        }
        _shutdownCts.Dispose();
    }
}
