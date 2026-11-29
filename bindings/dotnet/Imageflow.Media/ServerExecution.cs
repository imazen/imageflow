using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

namespace Imageflow.Media;

/// <summary>
/// Thread-safe <see cref="SafeHandle"/> owning a native <c>imageflow_context</c>.
/// Reference-counted by the CLR across concurrent P/Invoke calls, making
/// <see cref="RequestCancellation"/> safe to invoke from another thread while
/// <c>v2/execute</c> or <c>v1/execute</c> is running.
/// </summary>
public sealed class ImageflowContextHandle : SafeHandle
{
    public ImageflowContextHandle() : base(nint.Zero, ownsHandle: true) { }

    internal ImageflowContextHandle(nint raw) : base(nint.Zero, ownsHandle: true)
    {
        SetHandle(raw);
    }

    public override bool IsInvalid => handle == nint.Zero;

    /// <summary>Create a new native Imageflow context.</summary>
    public static ImageflowContextHandle Create(uint abiMajor = 3, uint abiMinor = 1)
    {
        nint raw = Native.ContextCreate(abiMajor, abiMinor);
        if (raw == nint.Zero)
        {
            throw new InvalidOperationException(
                $"imageflow_context_create({abiMajor}, {abiMinor}) returned null. " +
                "Verify the native libimageflow shared library matches ABI v3.1+.");
        }
        return new ImageflowContextHandle(raw);
    }

    /// <summary>
    /// Request cooperative cancellation on the native context from any thread.
    /// Safe and idempotent even if the context is concurrently being disposed.
    /// </summary>
    public void RequestCancellation()
    {
        bool addedRef = false;
        try
        {
            DangerousAddRef(ref addedRef);
            nint raw = DangerousGetHandle();
            if (raw != nint.Zero)
            {
                Native.ContextRequestCancellation(raw);
            }
        }
        catch (ObjectDisposedException)
        {
            // Already disposed before cancellation fired — nothing to cancel.
        }
        finally
        {
            if (addedRef)
            {
                DangerousRelease();
            }
        }
    }

    protected override bool ReleaseHandle()
    {
        if (handle != nint.Zero)
        {
            Native.ContextDestroy(handle);
            handle = nint.Zero;
        }
        return true;
    }
}

/// <summary>
/// Structured exception raised when a native Imageflow context operation fails,
/// preserving the HTTP-mapped status code, native error code, raw JSON payload,
/// and Rust <c>whereat</c> diagnostic location trace when present.
/// </summary>
public sealed class ImageflowNativeException : Exception
{
    public string Method { get; }
    public long HttpStatusCode { get; }
    public int NativeErrorCode { get; }
    public string RawResponseJson { get; }
    public string? WhereatTrace { get; }

    public ImageflowNativeException(
        string method,
        long httpStatusCode,
        int nativeErrorCode,
        string message,
        string rawResponseJson,
        string? whereatTrace)
        : base(FormatMessage(method, httpStatusCode, nativeErrorCode, message, whereatTrace))
    {
        Method = method;
        HttpStatusCode = httpStatusCode;
        NativeErrorCode = nativeErrorCode;
        RawResponseJson = rawResponseJson;
        WhereatTrace = whereatTrace;
    }

    private static string FormatMessage(
        string method,
        long httpStatusCode,
        int nativeErrorCode,
        string message,
        string? whereatTrace)
    {
        string headline = string.IsNullOrWhiteSpace(message)
            ? $"Imageflow native call '{method}' failed (HTTP {httpStatusCode}, code {nativeErrorCode})."
            : $"Imageflow native call '{method}' failed (HTTP {httpStatusCode}, code {nativeErrorCode}): {message}";
        return string.IsNullOrWhiteSpace(whereatTrace)
            ? headline
            : $"{headline}\n{whereatTrace}";
    }

    internal static ImageflowNativeException FromNativeFailure(
        string method,
        long httpStatusCode,
        int nativeErrorCode,
        string rawResponseJson,
        string? contextErrorText)
    {
        string combined = !string.IsNullOrWhiteSpace(contextErrorText)
            ? contextErrorText!
            : ExtractJsonMessage(rawResponseJson);

        string headline = combined;
        string? whereatTrace = null;
        int traceIdx = combined.IndexOf("whereat trace:", StringComparison.Ordinal);
        if (traceIdx >= 0)
        {
            headline = combined[..traceIdx].Trim();
            whereatTrace = combined[traceIdx..].Trim();
        }
        return new ImageflowNativeException(
            method,
            httpStatusCode,
            nativeErrorCode,
            headline,
            rawResponseJson,
            whereatTrace);
    }

    private static string ExtractJsonMessage(string rawJson)
    {
        if (string.IsNullOrWhiteSpace(rawJson))
        {
            return string.Empty;
        }
        try
        {
            using JsonDocument doc = JsonDocument.Parse(rawJson);
            if (doc.RootElement.ValueKind == JsonValueKind.Object)
            {
                if (doc.RootElement.TryGetProperty("message", out JsonElement msgEl)
                    && msgEl.ValueKind == JsonValueKind.String)
                {
                    return msgEl.GetString() ?? rawJson;
                }
                if (doc.RootElement.TryGetProperty("error", out JsonElement errEl)
                    && errEl.ValueKind == JsonValueKind.String)
                {
                    return errEl.GetString() ?? rawJson;
                }
            }
        }
        catch (JsonException)
        {
            // Keep raw payload as fallback when response isn't valid JSON.
        }
        return rawJson;
    }
}

/// <summary>
/// Exclusive ownership lease over a Pinned Object Heap (POH) <see cref="byte"/> array minted by
/// <see cref="PinnedBufferPool"/>.
/// <para>
/// Guarantees:
/// 1) The underlying array is ALWAYS allocated on the POH (<c>pinned: true</c>), making it safe
///    to borrow directly across FFI with <c>Lifetime.OutlivesContext = 1</c>.
/// 2) Double-dispose or concurrent <see cref="Dispose"/> calls return the array at most once.
/// 3) Active native borrows defer pool return until native context destruction completes,
///    preventing use-after-free or buffer-reuse corruption even under concurrent cancellation.
/// </para>
/// </summary>
public sealed class PinnedBufferLease : IDisposable
{
    private readonly PinnedBufferPool? _pool;
    private byte[]? _buffer;
    private int _length;
    private int _activeBorrows;
    private int _disposeRequested;
    private int _returned;

    internal PinnedBufferLease(PinnedBufferPool? pool, byte[] pinnedPohBuffer, int validLength)
    {
        _pool = pool;
        _buffer = pinnedPohBuffer;
        _length = validLength;
    }

    /// <summary>Number of valid payload bytes at the start of the pinned buffer.</summary>
    public int Length
    {
        get
        {
            ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposeRequested) != 0, this);
            return Volatile.Read(ref _length);
        }
    }

    /// <summary>Total allocated capacity of the underlying POH array.</summary>
    public int Capacity
    {
        get
        {
            byte[]? buf = Volatile.Read(ref _buffer);
            ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposeRequested) != 0 || buf is null, this);
            return buf.Length;
        }
    }

    /// <summary>Writable span over the full backing POH array (for filling before execution).</summary>
    public Span<byte> GetWritableSpan()
    {
        byte[]? buf = Volatile.Read(ref _buffer);
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposeRequested) != 0 || buf is null, this);
        if (Volatile.Read(ref _activeBorrows) > 0)
        {
            throw new InvalidOperationException(
                "Cannot mutate a PinnedBufferLease while a native Imageflow context holds an active borrow.");
        }
        return buf.AsSpan();
    }

    /// <summary>Update the valid payload length after writing into <see cref="GetWritableSpan"/>.</summary>
    public void SetLength(int length)
    {
        byte[]? buf = Volatile.Read(ref _buffer);
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposeRequested) != 0 || buf is null, this);
        if (Volatile.Read(ref _activeBorrows) > 0)
        {
            throw new InvalidOperationException(
                "Cannot resize a PinnedBufferLease while a native Imageflow context holds an active borrow.");
        }
        if ((uint)length > (uint)buf.Length)
        {
            throw new ArgumentOutOfRangeException(
                nameof(length),
                length,
                $"Length must be between 0 and capacity ({buf.Length}).");
        }
        Volatile.Write(ref _length, length);
    }

    /// <summary>Read-only view of the valid bytes (<c>0..Length</c>).</summary>
    public ReadOnlyMemory<byte> ValidMemory
    {
        get
        {
            byte[]? buf = Volatile.Read(ref _buffer);
            ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposeRequested) != 0 || buf is null, this);
            return buf.AsMemory(0, Volatile.Read(ref _length));
        }
    }

    /// <summary>
    /// Acquire a native borrow guard preventing pool return until <see cref="ReleaseBorrow"/> runs.
    /// </summary>
    internal (byte[] Buffer, int Length) AcquireBorrow()
    {
        Interlocked.Increment(ref _activeBorrows);
        byte[]? buf = Volatile.Read(ref _buffer);
        if (Volatile.Read(ref _disposeRequested) != 0 || buf is null)
        {
            if (Interlocked.Decrement(ref _activeBorrows) == 0)
            {
                TryReturnIfEligible();
            }
            throw new ObjectDisposedException(nameof(PinnedBufferLease));
        }
        return (buf, Volatile.Read(ref _length));
    }

    internal void ReleaseBorrow()
    {
        int remaining = Interlocked.Decrement(ref _activeBorrows);
        if (remaining < 0)
        {
            throw new InvalidOperationException("PinnedBufferLease borrow refcount underflow.");
        }
        if (remaining == 0 && Volatile.Read(ref _disposeRequested) != 0)
        {
            TryReturnIfEligible();
        }
    }

    public void Dispose()
    {
        Interlocked.Exchange(ref _disposeRequested, 1);
        if (Volatile.Read(ref _activeBorrows) == 0)
        {
            TryReturnIfEligible();
        }
    }

    private void TryReturnIfEligible()
    {
        if (Volatile.Read(ref _activeBorrows) != 0)
        {
            return;
        }
        if (Interlocked.Exchange(ref _returned, 1) != 0)
        {
            return;
        }
        byte[]? buf = Interlocked.Exchange(ref _buffer, null);
        if (buf is not null && _pool is not null)
        {
            _pool.ReturnInternal(buf);
        }
    }
}

/// <summary>
/// Thread-safe bucketed Pinned Object Heap (POH) buffer pool
/// (<see cref="GC.AllocateUninitializedArray{T}(int, bool)"/> with <c>pinned: true</c>).
/// Eliminates both Large Object Heap (&gt; 85 KiB) Gen-2 GC pauses and cross-FFI input copies
/// while enforcing a strict global pooled byte ceiling.
/// </summary>
public sealed class PinnedBufferPool : IDisposable
{
    private static readonly int[] BucketSizes =
    [
        64 * 1024,
        256 * 1024,
        512 * 1024,
        1024 * 1024,
        2 * 1024 * 1024,
        4 * 1024 * 1024,
    ];

    private readonly ConcurrentBag<byte[]>[] _buckets;
    private readonly long _maxTotalPooledBytes;
    private readonly bool _clearOnReturn;
    private long _pooledBytes;
    private int _disposed;

    public PinnedBufferPool(long maxTotalPooledBytes = 128L * 1024 * 1024, bool clearOnReturn = false)
    {
        if (maxTotalPooledBytes < 0)
        {
            throw new ArgumentOutOfRangeException(
                nameof(maxTotalPooledBytes),
                maxTotalPooledBytes,
                "maxTotalPooledBytes must be non-negative.");
        }
        _maxTotalPooledBytes = maxTotalPooledBytes;
        _clearOnReturn = clearOnReturn;
        _buckets = new ConcurrentBag<byte[]>[BucketSizes.Length];
        for (int i = 0; i < BucketSizes.Length; i++)
        {
            _buckets[i] = new ConcurrentBag<byte[]>();
        }
    }

    /// <summary>Current bytes retained in pool buckets.</summary>
    public long PooledBytes => Volatile.Read(ref _pooledBytes);

    /// <summary>Maximum pooled bytes budget configured for this pool.</summary>
    public long MaxTotalPooledBytes => _maxTotalPooledBytes;

    private static int BucketIndex(int minLength)
    {
        for (int i = 0; i < BucketSizes.Length; i++)
        {
            if (minLength <= BucketSizes[i])
            {
                return i;
            }
        }
        return -1;
    }

    /// <summary>Rent a POH buffer with at least <paramref name="minLength"/> bytes capacity.</summary>
    public PinnedBufferLease Rent(int minLength)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        if (minLength < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(minLength), minLength, "minLength must be non-negative.");
        }
        int idx = BucketIndex(minLength);
        if (idx >= 0 && _buckets[idx].TryTake(out byte[]? existing))
        {
            Interlocked.Add(ref _pooledBytes, -existing.Length);
            return new PinnedBufferLease(this, existing, 0);
        }
        int allocSize = idx >= 0 ? BucketSizes[idx] : Math.Max(1, minLength);
        byte[] fresh = GC.AllocateUninitializedArray<byte>(allocSize, pinned: true);
        return new PinnedBufferLease(idx >= 0 ? this : null, fresh, 0);
    }

    /// <summary>Copy a managed byte span into a rented POH lease.</summary>
    public PinnedBufferLease RentCopy(ReadOnlySpan<byte> data)
    {
        PinnedBufferLease lease = Rent(data.Length);
        try
        {
            data.CopyTo(lease.GetWritableSpan());
            lease.SetLength(data.Length);
            return lease;
        }
        catch
        {
            lease.Dispose();
            throw;
        }
    }

    /// <summary>
    /// Stream <paramref name="source"/> directly into a rented POH lease without allocating
    /// ephemeral LOH arrays, enforcing <paramref name="maxBytes"/> and releasing the buffer on
    /// any read failure or cancellation.
    /// </summary>
    public async Task<PinnedBufferLease> ReadStreamAsync(
        Stream source,
        long? contentLength,
        int maxBytes,
        CancellationToken ct)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentNullException.ThrowIfNull(source);
        if (maxBytes <= 0)
        {
            throw new ArgumentOutOfRangeException(nameof(maxBytes), maxBytes, "maxBytes must be positive.");
        }
        if (contentLength is > 0 && contentLength.Value > maxBytes)
        {
            throw new InvalidOperationException(
                $"Input stream declared length ({contentLength.Value} bytes) exceeds maxBytes ({maxBytes} bytes).");
        }

        int initialCap = contentLength is > 0
            ? (int)Math.Min(contentLength.Value, maxBytes)
            : Math.Min(256 * 1024, maxBytes);
        PinnedBufferLease current = Rent(initialCap);
        int offset = 0;
        try
        {
            while (true)
            {
                ct.ThrowIfCancellationRequested();
                if (offset >= maxBytes)
                {
                    // Probe 1 byte to distinguish exact-cap EOF from overflow without mutating payload.
                    byte[] probe = new byte[1];
                    int extra = await source.ReadAsync(probe.AsMemory(0, 1), ct).ConfigureAwait(false);
                    if (extra == 0)
                    {
                        current.SetLength(offset);
                        return current;
                    }
                    throw new InvalidOperationException(
                        $"Input stream exceeded maxBytes limit ({maxBytes} bytes).");
                }

                byte[] backing = current.AcquireBorrow().Buffer;
                current.ReleaseBorrow();

                if (offset == backing.Length)
                {
                    int nextCap = (int)Math.Min((long)backing.Length * 2, maxBytes);
                    PinnedBufferLease grown = Rent(nextCap);
                    try
                    {
                        backing.AsSpan(0, offset).CopyTo(grown.GetWritableSpan());
                    }
                    catch
                    {
                        grown.Dispose();
                        throw;
                    }
                    current.Dispose();
                    current = grown;
                    backing = current.AcquireBorrow().Buffer;
                    current.ReleaseBorrow();
                }

                int remainingToCap = Math.Min(backing.Length - offset, maxBytes - offset);
                int read = await source
                    .ReadAsync(backing.AsMemory(offset, remainingToCap), ct)
                    .ConfigureAwait(false);
                if (read == 0)
                {
                    current.SetLength(offset);
                    return current;
                }
                offset += read;
            }
        }
        catch
        {
            current.Dispose();
            throw;
        }
    }

    internal void ReturnInternal(byte[] buffer)
    {
        if (Volatile.Read(ref _disposed) != 0)
        {
            return;
        }
        int idx = BucketIndex(buffer.Length);
        if (idx < 0 || buffer.Length != BucketSizes[idx])
        {
            return;
        }
        if (_clearOnReturn)
        {
            Array.Clear(buffer, 0, buffer.Length);
        }
        long after = Interlocked.Add(ref _pooledBytes, buffer.Length);
        if (after <= _maxTotalPooledBytes && Volatile.Read(ref _disposed) == 0)
        {
            _buckets[idx].Add(buffer);
        }
        else
        {
            Interlocked.Add(ref _pooledBytes, -buffer.Length);
        }
    }

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        for (int i = 0; i < _buckets.Length; i++)
        {
            while (_buckets[i].TryTake(out byte[]? buf))
            {
                Interlocked.Add(ref _pooledBytes, -buf.Length);
            }
        }
    }
}

/// <summary>
/// Bounded dedicated OS compute worker pool with persistent 2 MiB-stack background threads
/// isolated from <c>.NET TP Worker</c> threads so native codec execution never starves
/// Kestrel HTTP I/O or L1 cache hits.
/// <para>
/// Thread-safety &amp; failure guarantees:
/// - Bounded queue backpressure (<see cref="MaxQueuedItems"/>) with cooperative pre-dequeue cancellation.
/// - <see cref="TaskCreationOptions.RunContinuationsAsynchronously"/> prevents user continuations from
///   hijacking dedicated compute threads.
/// - Unhandled exceptions inside work items fault only that item's <see cref="Task"/> (workers stay alive).
/// - Idempotent <see cref="Dispose"/> cleanly cancels/faults all queued waiters (never hangs awaiting callers).
/// </para>
/// </summary>
public sealed class DedicatedComputePool : IDisposable
{
    private interface IWorkItem
    {
        void TryCancelBeforeRun(Exception? overrideException);
        void ExecuteOnWorker();
    }

    private sealed class WorkItem<T> : IWorkItem
    {
        private readonly DedicatedComputePool _owner;
        private readonly Func<CancellationToken, T> _func;
        private readonly CancellationToken _ct;
        private readonly TaskCompletionSource<T> _tcs;
        private CancellationTokenRegistration _cancelReg;
        // 0 = Pending, 1 = Running, 2 = Cancelled/Aborted
        private int _state;

        public WorkItem(
            DedicatedComputePool owner,
            Func<CancellationToken, T> func,
            CancellationToken ct)
        {
            _owner = owner;
            _func = func;
            _ct = ct;
            _tcs = new TaskCompletionSource<T>(TaskCreationOptions.RunContinuationsAsynchronously);
        }

        public Task<T> Task => _tcs.Task;

        public void RegisterCancellation()
        {
            if (_ct.CanBeCanceled)
            {
                _cancelReg = _ct.Register(
                    static state => ((WorkItem<T>)state!).TryCancelBeforeRun(overrideException: null),
                    this);
            }
        }

        public void TryCancelBeforeRun(Exception? overrideException)
        {
            if (Interlocked.CompareExchange(ref _state, 2, 0) != 0)
            {
                return;
            }
            _cancelReg.Dispose();
            _owner.ReleaseQueueSlot();
            if (overrideException is not null)
            {
                _tcs.TrySetException(overrideException);
            }
            else
            {
                _tcs.TrySetCanceled(_ct);
            }
        }

        public void ExecuteOnWorker()
        {
            if (Interlocked.CompareExchange(ref _state, 1, 0) != 0)
            {
                return;
            }
            _cancelReg.Dispose();
            _owner.ReleaseQueueSlot();
            Interlocked.Increment(ref _owner._activeCount);
            try
            {
                if (_ct.IsCancellationRequested)
                {
                    _tcs.TrySetCanceled(_ct);
                    return;
                }
                T result = _func(_ct);
                _tcs.TrySetResult(result);
            }
            catch (OperationCanceledException oce)
            {
                _tcs.TrySetCanceled(oce.CancellationToken.CanBeCanceled ? oce.CancellationToken : _ct);
            }
            catch (Exception ex)
            {
                _tcs.TrySetException(ex);
            }
            finally
            {
                Interlocked.Decrement(ref _owner._activeCount);
            }
        }
    }

    private readonly ConcurrentQueue<IWorkItem> _queue = new();
    private readonly SemaphoreSlim _queueSlots;
    private readonly SemaphoreSlim _workAvailable = new(0);
    private readonly CancellationTokenSource _shutdownCts = new();
    private readonly Thread[] _workers;
    private int _queuedCount;
    private int _activeCount;
    private int _disposed;

    public int WorkerCount => _workers.Length;
    public int MaxQueuedItems { get; }
    public int QueuedCount => Volatile.Read(ref _queuedCount);
    public int ActiveCount => Volatile.Read(ref _activeCount);

    public DedicatedComputePool(
        int workerCount = 0,
        int stackSizeBytes = 2 * 1024 * 1024,
        int maxQueuedItems = 0,
        string threadNamePrefix = "imageflow-compute")
    {
        int n = workerCount > 0 ? workerCount : Math.Max(1, Environment.ProcessorCount);
        if (stackSizeBytes < 256 * 1024)
        {
            throw new ArgumentOutOfRangeException(
                nameof(stackSizeBytes),
                stackSizeBytes,
                "stackSizeBytes must be at least 256 KiB (2 MiB recommended for native codecs).");
        }
        MaxQueuedItems = maxQueuedItems > 0 ? maxQueuedItems : Math.Max(64, n * 16);
        _queueSlots = new SemaphoreSlim(MaxQueuedItems, MaxQueuedItems);
        _workers = new Thread[n];
        for (int i = 0; i < n; i++)
        {
            var thread = new Thread(WorkerLoop, stackSizeBytes)
            {
                IsBackground = true,
                Name = $"{threadNamePrefix}-{i}",
            };
            thread.Start();
            _workers[i] = thread;
        }
    }

    internal void ReleaseQueueSlot()
    {
        Interlocked.Decrement(ref _queuedCount);
        _queueSlots.Release();
    }

    /// <summary>
    /// Enqueue CPU-bound native work on a dedicated compute OS thread, honoring
    /// <paramref name="ct"/> both while awaiting queue capacity / worker pickup and during execution.
    /// </summary>
    public async Task<T> RunAsync<T>(Func<CancellationToken, T> func, CancellationToken ct = default)
    {
        ArgumentNullException.ThrowIfNull(func);
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ct.ThrowIfCancellationRequested();

        // Wait for bounded queue backpressure slot (aborts cleanly on caller ct or pool shutdown).
        CancellationTokenSource linked;
        try
        {
            linked = CancellationTokenSource.CreateLinkedTokenSource(ct, _shutdownCts.Token);
        }
        catch (ObjectDisposedException)
        {
            throw new ObjectDisposedException(nameof(DedicatedComputePool));
        }
        using (linked)
        {
            try
            {
                await _queueSlots.WaitAsync(linked.Token).ConfigureAwait(false);
            }
            catch (OperationCanceledException) when (Volatile.Read(ref _disposed) != 0)
            {
                throw new ObjectDisposedException(nameof(DedicatedComputePool));
            }
        }

        if (Volatile.Read(ref _disposed) != 0)
        {
            _queueSlots.Release();
            throw new ObjectDisposedException(nameof(DedicatedComputePool));
        }

        Interlocked.Increment(ref _queuedCount);
        var item = new WorkItem<T>(this, func, ct);
        item.RegisterCancellation();
        _queue.Enqueue(item);
        _workAvailable.Release();

        // Double-check against concurrent Dispose racing Enqueue so no item can strand uncancelled.
        if (Volatile.Read(ref _disposed) != 0)
        {
            item.TryCancelBeforeRun(new ObjectDisposedException(nameof(DedicatedComputePool)));
        }
        return await item.Task.ConfigureAwait(false);
    }

    private void WorkerLoop()
    {
        CancellationToken stop = _shutdownCts.Token;
        while (!stop.IsCancellationRequested)
        {
            try
            {
                _workAvailable.Wait(stop);
            }
            catch (OperationCanceledException)
            {
                break;
            }
            if (_queue.TryDequeue(out IWorkItem? item))
            {
                item.ExecuteOnWorker();
            }
        }
    }

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        _shutdownCts.Cancel();

        var disposedEx = new ObjectDisposedException(nameof(DedicatedComputePool));
        while (_queue.TryDequeue(out IWorkItem? pending))
        {
            pending.TryCancelBeforeRun(disposedEx);
        }

        foreach (Thread t in _workers)
        {
            if (t != Thread.CurrentThread)
            {
                t.Join(TimeSpan.FromSeconds(5));
            }
        }
        // Drain any stragglers enqueued right on the Dispose race boundary.
        while (_queue.TryDequeue(out IWorkItem? straggler))
        {
            straggler.TryCancelBeforeRun(disposedEx);
        }
        _shutdownCts.Dispose();
    }
}

/// <summary>Parsed summary of a <c>v2/estimate</c> admission and working-set report.</summary>
/// <summary>Encoded <c>v2/execute</c> output with its authoritative MIME type.</summary>
/// <param name="Data">Encoded output bytes.</param>
/// <param name="ContentType">MIME type reported by <c>v2/execute</c> (or detected from the bytes).</param>
/// <param name="RawResponseJson">Raw <c>v2/execute</c> response JSON.</param>
public sealed record V2ExecuteOutput(byte[] Data, string ContentType, string RawResponseJson);

public sealed class V2EstimateSummary
{
    public long? EstimatedPeakMemoryBytes { get; init; }
    public long? EstimatedWorkingSetBytes { get; init; }
    public long? EstimatedPixels { get; init; }
    public bool NeedsLength { get; init; }
    public bool NeedsRange { get; init; }
    public bool? NeedsPatch { get; init; }
    public bool NeedsReplay { get; init; }
    public string RawJson { get; init; } = string.Empty;
}

/// <summary>
/// Production server executor combining <see cref="PinnedBufferPool"/>,
/// <see cref="DedicatedComputePool"/>, deferred zero-copy <c>v2/execute</c>, and automatic
/// fallback to <see cref="MediaJob.ExecuteAsync"/> streaming for large or unbounded streams.
/// </summary>
public sealed class ImageflowServerExecutor : IDisposable
{
    private static readonly byte[] V1ExecuteMethod = Encoding.UTF8.GetBytes("v1/execute\0");
    private static readonly byte[] V2ConfigureMethod = Encoding.UTF8.GetBytes("v2/configure_context\0");
    private static readonly byte[] V2DeferredPayload = Encoding.UTF8.GetBytes("{\"input_registration\":\"deferred\"}");
    private static readonly byte[] V2ExecuteMethod = Encoding.UTF8.GetBytes("v2/execute\0");
    private static readonly byte[] V2EstimateMethod = Encoding.UTF8.GetBytes("v2/estimate\0");

    private readonly PinnedBufferPool _bufferPool;
    private readonly DedicatedComputePool _computePool;
    private readonly bool _ownsPools;
    private int _disposed;

    /// <summary>
    /// Threshold at or below which known-length streams use the 1-call zero-copy POH fast path
    /// instead of chunked streaming IPC (default: 4 MiB).
    /// </summary>
    public int ZeroCopyThresholdBytes { get; }

    public PinnedBufferPool BufferPool => _bufferPool;
    public DedicatedComputePool ComputePool => _computePool;

    public ImageflowServerExecutor(
        int workerCount = 0,
        int zeroCopyThresholdBytes = 4 * 1024 * 1024,
        long maxPooledBytes = 128L * 1024 * 1024,
        int maxQueuedItems = 0,
        bool clearBuffersOnReturn = false)
    {
        if (zeroCopyThresholdBytes <= 0)
        {
            throw new ArgumentOutOfRangeException(
                nameof(zeroCopyThresholdBytes),
                zeroCopyThresholdBytes,
                "zeroCopyThresholdBytes must be positive.");
        }
        ZeroCopyThresholdBytes = zeroCopyThresholdBytes;
        _bufferPool = new PinnedBufferPool(maxPooledBytes, clearBuffersOnReturn);
        _computePool = new DedicatedComputePool(workerCount, maxQueuedItems: maxQueuedItems);
        _ownsPools = true;
    }

    public ImageflowServerExecutor(
        PinnedBufferPool bufferPool,
        DedicatedComputePool computePool,
        int zeroCopyThresholdBytes = 4 * 1024 * 1024,
        bool ownsPools = false)
    {
        _bufferPool = bufferPool ?? throw new ArgumentNullException(nameof(bufferPool));
        _computePool = computePool ?? throw new ArgumentNullException(nameof(computePool));
        if (zeroCopyThresholdBytes <= 0)
        {
            throw new ArgumentOutOfRangeException(
                nameof(zeroCopyThresholdBytes),
                zeroCopyThresholdBytes,
                "zeroCopyThresholdBytes must be positive.");
        }
        ZeroCopyThresholdBytes = zeroCopyThresholdBytes;
        _ownsPools = ownsPools;
    }

    /// <summary>
    /// Execute a canonical <c>v2/execute</c> envelope on a dedicated OS compute thread with
    /// zero-copy POH input borrowing (<c>Lifetime.OutlivesContext = 1</c>) and cooperative
    /// <see cref="CancellationToken"/> propagation into native Rust execution.
    /// </summary>
    public async Task<byte[]> ExecuteV2ZeroCopyAsync(
        PinnedBufferLease input,
        string v2EnvelopeJson,
        CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentNullException.ThrowIfNull(input);
        ArgumentException.ThrowIfNullOrWhiteSpace(v2EnvelopeJson);

        V2ExecuteOutput result = await ExecuteV2ZeroCopyWithInfoAsync(input, v2EnvelopeJson, ct)
            .ConfigureAwait(false);
        return result.Data;
    }

    /// <summary>
    /// Like <see cref="ExecuteV2ZeroCopyAsync"/>, but also returns the output MIME type reported by
    /// the <c>v2/execute</c> response. With <c>"format":"auto"</c> the encoder that runs depends on
    /// <c>"effort"</c> and the source, so this response field, not the request, says which format
    /// came out. Falls back to <see cref="ImageContentType.Detect"/> when the response omits it.
    /// </summary>
    public async Task<V2ExecuteOutput> ExecuteV2ZeroCopyWithInfoAsync(
        PinnedBufferLease input,
        string v2EnvelopeJson,
        CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentNullException.ThrowIfNull(input);
        ArgumentException.ThrowIfNullOrWhiteSpace(v2EnvelopeJson);

        // Pin borrow BEFORE queueing so even if the caller disposes `input` while waiting,
        // the POH array cannot return to the pool until native ContextDestroy completes!
        (byte[] pinnedBuf, int srcLen) = input.AcquireBorrow();
        try
        {
            (byte[] data, string respJson) = await _computePool
                .RunAsync(
                    token => ExecuteV2ZeroCopyCore(pinnedBuf, srcLen, v2EnvelopeJson, token),
                    ct)
                .ConfigureAwait(false);
            string contentType = ImageContentType.FromV2ExecuteResponse(respJson)
                ?? ImageContentType.Detect(data);
            return new V2ExecuteOutput(data, contentType, respJson);
        }
        finally
        {
            input.ReleaseBorrow();
        }
    }

    /// <summary>
    /// Execute a legacy <c>v1/execute</c> IR4 querystring on a dedicated OS compute thread with
    /// zero-copy POH input borrowing and cooperative cancellation.
    /// </summary>
    public async Task<byte[]> ExecuteV1Ir4ZeroCopyAsync(
        PinnedBufferLease input,
        string ir4Querystring,
        CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentNullException.ThrowIfNull(input);
        ArgumentNullException.ThrowIfNull(ir4Querystring);

        (byte[] pinnedBuf, int srcLen) = input.AcquireBorrow();
        try
        {
            return await _computePool
                .RunAsync(
                    token => ExecuteV1Ir4ZeroCopyCore(pinnedBuf, srcLen, ir4Querystring, token),
                    ct)
                .ConfigureAwait(false);
        }
        finally
        {
            input.ReleaseBorrow();
        }
    }

    /// <summary>
    /// Automatically route <paramref name="source"/> to the fastest safe path:
    /// - Streams with known length <c>&lt;= ZeroCopyThresholdBytes</c> stream directly into
    ///   <see cref="PinnedBufferPool"/> and run 1-call zero-copy <c>v2/execute</c> on
    ///   <see cref="DedicatedComputePool"/>.
    /// - Larger or unknown-length streams (video, multi-megapixel uploads, pipes) route directly
    ///   through <see cref="MediaJob.ExecuteAsync"/> using <see cref="StreamInputAdapter"/> with
    ///   <paramref name="contentLength"/> passed as <c>knownLength</c>.
    /// </summary>
    public async Task<byte[]> ExecuteV2FromStreamAsync(
        Stream source,
        long? contentLength,
        string v2EnvelopeJson,
        CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentNullException.ThrowIfNull(source);
        ArgumentException.ThrowIfNullOrWhiteSpace(v2EnvelopeJson);

        if (contentLength is >= 0 && contentLength.Value <= ZeroCopyThresholdBytes)
        {
            using PinnedBufferLease lease = await _bufferPool
                .ReadStreamAsync(source, contentLength, ZeroCopyThresholdBytes, ct)
                .ConfigureAwait(false);
            return await ExecuteV2ZeroCopyAsync(lease, v2EnvelopeJson, ct).ConfigureAwait(false);
        }

        // Large or unbounded stream -> sans-I/O async streaming pipeline (avoids buffering in RAM).
        using ImageflowContextHandle ctx = ImageflowContextHandle.Create();
        using var outMs = new MemoryStream(32 * 1024);
        await using var inAdapter = new StreamInputAdapter(source, leaveOpen: true, knownLength: contentLength);
        await using var outAdapter = new StreamOutputAdapter(outMs, leaveOpen: true);
        MediaResult res = await MediaJob.ExecuteAsync(
            ctx,
            v2EnvelopeJson,
            new Dictionary<int, IMediaInputAdapter> { [0] = inAdapter },
            new Dictionary<int, IMediaOutputAdapter> { [1] = outAdapter },
            cancellationToken: ct).ConfigureAwait(false);
        if (!res.Succeeded)
        {
            if (ct.IsCancellationRequested)
            {
                throw new OperationCanceledException("Imageflow streaming execution was cancelled.", ct);
            }
            throw ImageflowNativeException.FromNativeFailure(
                "stream/v2/execute",
                httpStatusCode: 500,
                nativeErrorCode: 0,
                rawResponseJson: res.ResultJson,
                contextErrorText: null);
        }
        return outMs.ToArray();
    }

    /// <summary>
    /// Run a non-mutating header-only <c>v2/estimate</c> probe to inspect predicted peak memory,
    /// working set, and startup I/O requirements before scheduling heavy work.
    /// </summary>
    public async Task<V2EstimateSummary> EstimateV2Async(
        ReadOnlyMemory<byte> headerBytes,
        string v2EnvelopeJson,
        CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ArgumentException.ThrowIfNullOrWhiteSpace(v2EnvelopeJson);

        using PinnedBufferLease lease = _bufferPool.RentCopy(headerBytes.Span);
        (byte[] pinnedBuf, int srcLen) = lease.AcquireBorrow();
        try
        {
            string rawJson = await _computePool
                .RunAsync(
                    token => EstimateV2Core(pinnedBuf, srcLen, v2EnvelopeJson, token),
                    ct)
                .ConfigureAwait(false);
            return ParseEstimateSummary(rawJson);
        }
        finally
        {
            lease.ReleaseBorrow();
        }
    }

    private static unsafe (byte[] Data, string ResponseJson) ExecuteV2ZeroCopyCore(
        byte[] pinnedSource,
        int sourceLen,
        string v2EnvelopeJson,
        CancellationToken ct)
    {
        // Declaration order is CRITICAL: `cancelReg` is disposed BEFORE `ctx`, guaranteeing
        // any concurrent RequestCancellation callback finishes before ContextDestroy runs.
        using ImageflowContextHandle ctx = ImageflowContextHandle.Create();
        using CancellationTokenRegistration cancelReg = ct.CanBeCanceled
            ? ct.Register(static s => ((ImageflowContextHandle)s!).RequestCancellation(), ctx)
            : default;

        bool addedRef = false;
        try
        {
            ctx.DangerousAddRef(ref addedRef);
            nint raw = ctx.DangerousGetHandle();

            SendJsonChecked(raw, "v2/configure_context", V2ConfigureMethod, V2DeferredPayload, ct);

            byte* srcPtr = (byte*)Unsafe.AsPointer(ref MemoryMarshal.GetArrayDataReference(pinnedSource));
            if (!Native.ContextAddInputBuffer(raw, 0, srcPtr, (nuint)sourceLen, WireConstants.LifetimeOutlivesContext))
            {
                throw BuildContextError(raw, "imageflow_context_add_input_buffer", string.Empty, ct);
            }
            if (!Native.ContextAddOutputBuffer(raw, 1))
            {
                throw BuildContextError(raw, "imageflow_context_add_output_buffer", string.Empty, ct);
            }

            int maxUtf8 = Encoding.UTF8.GetMaxByteCount(v2EnvelopeJson.Length);
            Span<byte> payloadBuf = maxUtf8 <= 2048 ? stackalloc byte[2048] : new byte[maxUtf8];
            int payloadLen = Encoding.UTF8.GetBytes(v2EnvelopeJson, payloadBuf);
            string respJson = SendJsonChecked(raw, "v2/execute", V2ExecuteMethod, payloadBuf[..payloadLen], ct);

            if (!Native.ContextGetOutputBufferById(raw, 1, out byte* resPtr, out nuint resLen))
            {
                throw BuildContextError(raw, "imageflow_context_get_output_buffer_by_id", string.Empty, ct);
            }
            byte[] output = GC.AllocateUninitializedArray<byte>(checked((int)resLen));
            if (output.Length > 0)
            {
                new ReadOnlySpan<byte>(resPtr, output.Length).CopyTo(output);
            }
            return (output, respJson);
        }
        finally
        {
            if (addedRef)
            {
                ctx.DangerousRelease();
            }
            GC.KeepAlive(pinnedSource);
        }
    }

    private static unsafe byte[] ExecuteV1Ir4ZeroCopyCore(
        byte[] pinnedSource,
        int sourceLen,
        string ir4Query,
        CancellationToken ct)
    {
        using ImageflowContextHandle ctx = ImageflowContextHandle.Create();
        using CancellationTokenRegistration cancelReg = ct.CanBeCanceled
            ? ct.Register(static s => ((ImageflowContextHandle)s!).RequestCancellation(), ctx)
            : default;

        bool addedRef = false;
        try
        {
            ctx.DangerousAddRef(ref addedRef);
            nint raw = ctx.DangerousGetHandle();

            byte* srcPtr = (byte*)Unsafe.AsPointer(ref MemoryMarshal.GetArrayDataReference(pinnedSource));
            if (!Native.ContextAddInputBuffer(raw, 0, srcPtr, (nuint)sourceLen, WireConstants.LifetimeOutlivesContext))
            {
                throw BuildContextError(raw, "imageflow_context_add_input_buffer", string.Empty, ct);
            }
            if (!Native.ContextAddOutputBuffer(raw, 1))
            {
                throw BuildContextError(raw, "imageflow_context_add_output_buffer", string.Empty, ct);
            }

            string escaped = ir4Query.Replace("\\", "\\\\").Replace("\"", "\\\"");
            string payload = $"{{\"framewise\":{{\"steps\":[{{\"command_string\":{{\"kind\":\"ir4\",\"value\":\"{escaped}\",\"decode\":0,\"encode\":1}}}}]}}}}";
            int maxUtf8 = Encoding.UTF8.GetMaxByteCount(payload.Length);
            Span<byte> payloadBuf = maxUtf8 <= 1024 ? stackalloc byte[1024] : new byte[maxUtf8];
            int payloadLen = Encoding.UTF8.GetBytes(payload, payloadBuf);
            SendJsonChecked(raw, "v1/execute", V1ExecuteMethod, payloadBuf[..payloadLen], ct);

            if (!Native.ContextGetOutputBufferById(raw, 1, out byte* resPtr, out nuint resLen))
            {
                throw BuildContextError(raw, "imageflow_context_get_output_buffer_by_id", string.Empty, ct);
            }
            byte[] output = GC.AllocateUninitializedArray<byte>(checked((int)resLen));
            if (output.Length > 0)
            {
                new ReadOnlySpan<byte>(resPtr, output.Length).CopyTo(output);
            }
            return output;
        }
        finally
        {
            if (addedRef)
            {
                ctx.DangerousRelease();
            }
            GC.KeepAlive(pinnedSource);
        }
    }

    private static unsafe string EstimateV2Core(
        byte[] pinnedSource,
        int sourceLen,
        string v2EnvelopeJson,
        CancellationToken ct)
    {
        using ImageflowContextHandle ctx = ImageflowContextHandle.Create();
        using CancellationTokenRegistration cancelReg = ct.CanBeCanceled
            ? ct.Register(static s => ((ImageflowContextHandle)s!).RequestCancellation(), ctx)
            : default;

        bool addedRef = false;
        try
        {
            ctx.DangerousAddRef(ref addedRef);
            nint raw = ctx.DangerousGetHandle();

            SendJsonChecked(raw, "v2/configure_context", V2ConfigureMethod, V2DeferredPayload, ct);

            byte* srcPtr = (byte*)Unsafe.AsPointer(ref MemoryMarshal.GetArrayDataReference(pinnedSource));
            if (!Native.ContextAddInputBuffer(raw, 0, srcPtr, (nuint)sourceLen, WireConstants.LifetimeOutlivesContext))
            {
                throw BuildContextError(raw, "imageflow_context_add_input_buffer", string.Empty, ct);
            }

            int maxUtf8 = Encoding.UTF8.GetMaxByteCount(v2EnvelopeJson.Length);
            Span<byte> payloadBuf = maxUtf8 <= 2048 ? stackalloc byte[2048] : new byte[maxUtf8];
            int payloadLen = Encoding.UTF8.GetBytes(v2EnvelopeJson, payloadBuf);
            return SendJsonChecked(raw, "v2/estimate", V2EstimateMethod, payloadBuf[..payloadLen], ct);
        }
        finally
        {
            if (addedRef)
            {
                ctx.DangerousRelease();
            }
            GC.KeepAlive(pinnedSource);
        }
    }

    private static unsafe string SendJsonChecked(
        nint rawCtx,
        string methodName,
        byte[] methodNullTerm,
        ReadOnlySpan<byte> payloadUtf8,
        CancellationToken ct)
    {
        fixed (byte* mPtr = methodNullTerm)
        fixed (byte* pPtr = payloadUtf8)
        {
            nint resp = Native.ContextSendJson(rawCtx, mPtr, pPtr, (nuint)payloadUtf8.Length);
            if (resp == nint.Zero)
            {
                throw BuildContextError(rawCtx, methodName, string.Empty, ct);
            }
            try
            {
                bool ok = Native.JsonResponseRead(rawCtx, resp, out long statusCode, out byte* outPtr, out nuint outLen);
                string respJson = outLen > 0
                    ? Encoding.UTF8.GetString(new ReadOnlySpan<byte>(outPtr, checked((int)outLen)))
                    : string.Empty;
                if (!ok || statusCode != 200 || Native.ContextHasError(rawCtx))
                {
                    if (ct.IsCancellationRequested)
                    {
                        throw new OperationCanceledException(
                            $"Imageflow '{methodName}' was cancelled.",
                            ct);
                    }
                    throw BuildContextError(rawCtx, methodName, respJson, ct, statusCode);
                }
                return respJson;
            }
            finally
            {
                Native.JsonResponseDestroy(rawCtx, resp);
            }
        }
    }

    private static unsafe Exception BuildContextError(
        nint rawCtx,
        string method,
        string rawResponseJson,
        CancellationToken ct,
        long fallbackHttpStatus = 500)
    {
        if (ct.IsCancellationRequested)
        {
            return new OperationCanceledException($"Imageflow '{method}' was cancelled.", ct);
        }
        int errCode = Native.ContextErrorCode(rawCtx);
        int httpCode = Native.ContextErrorAsHttpCode(rawCtx);
        long resolvedHttp = httpCode > 0 ? httpCode : fallbackHttpStatus;

        string? contextText = null;
        Span<byte> errBuf = stackalloc byte[4096];
        fixed (byte* ePtr = errBuf)
        {
            if (Native.ContextErrorWriteToBuffer(rawCtx, ePtr, (nuint)errBuf.Length, out nuint written)
                && written > 0)
            {
                int len = (int)Math.Min(written, (nuint)errBuf.Length);
                if (len > 0 && errBuf[len - 1] == 0)
                {
                    len--;
                }
                contextText = Encoding.UTF8.GetString(errBuf[..len]);
            }
        }
        return ImageflowNativeException.FromNativeFailure(
            method,
            resolvedHttp,
            errCode,
            rawResponseJson,
            contextText);
    }

    private static V2EstimateSummary ParseEstimateSummary(string rawJson)
    {
        using JsonDocument doc = JsonDocument.Parse(rawJson);
        JsonElement root = doc.RootElement;
        if (root.TryGetProperty("data", out JsonElement dataEl) && dataEl.ValueKind == JsonValueKind.Object)
        {
            root = dataEl;
        }
        JsonElement deps = root.TryGetProperty("startup_dependencies", out JsonElement d)
            ? d
            : default;

        static long? ReadOptLong(JsonElement obj, string prop)
        {
            if (obj.ValueKind != JsonValueKind.Object || !obj.TryGetProperty(prop, out JsonElement el))
            {
                return null;
            }
            if (el.ValueKind == JsonValueKind.String
                && long.TryParse(el.GetString(), NumberStyles.Integer, CultureInfo.InvariantCulture, out long sVal))
            {
                return sVal;
            }
            if (el.ValueKind == JsonValueKind.Number && el.TryGetInt64(out long nVal))
            {
                return nVal;
            }
            return null;
        }

        static bool ReadBool(JsonElement obj, string prop) =>
            obj.ValueKind == JsonValueKind.Object
            && obj.TryGetProperty(prop, out JsonElement el)
            && el.ValueKind == JsonValueKind.True;

        bool? needsPatch = null;
        if (deps.ValueKind == JsonValueKind.Object && deps.TryGetProperty("needs_patch", out JsonElement np))
        {
            if (np.ValueKind == JsonValueKind.True) needsPatch = true;
            else if (np.ValueKind == JsonValueKind.False) needsPatch = false;
        }

        return new V2EstimateSummary
        {
            EstimatedPeakMemoryBytes = ReadOptLong(root, "estimated_peak_memory_bytes"),
            EstimatedWorkingSetBytes = ReadOptLong(root, "estimated_working_set_bytes"),
            EstimatedPixels = ReadOptLong(root, "estimated_pixels"),
            NeedsLength = ReadBool(deps, "needs_length"),
            NeedsRange = ReadBool(deps, "needs_range"),
            NeedsPatch = needsPatch,
            NeedsReplay = ReadBool(deps, "needs_replay"),
            RawJson = rawJson,
        };
    }

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        if (_ownsPools)
        {
            _computePool.Dispose();
            _bufferPool.Dispose();
        }
    }
}
