using System;
using System.IO;
using System.Threading;
using System.Threading.Tasks;

namespace Imageflow.Media;

/// <summary>
/// <see cref="Stream"/> input adapter with leave-open default, optional <c>knownLength</c> hint
/// for non-seekable streams (such as HTTP responses), and serialized seek+read for range access.
/// </summary>
public sealed class StreamInputAdapter : IMediaInputAdapter
{
    private readonly Stream _stream;
    private readonly bool _leaveOpen;
    private readonly long _origin;
    private readonly long? _knownLength;
    private readonly SemaphoreSlim? _posLock;
    private int _disposed;

    public StreamInputAdapter(Stream stream, bool leaveOpen = true)
        : this(stream, leaveOpen, knownLength: null)
    {
    }

    public StreamInputAdapter(Stream stream, bool leaveOpen, long? knownLength)
    {
        _stream = stream ?? throw new ArgumentNullException(nameof(stream));
        if (knownLength is < 0)
        {
            throw new ArgumentOutOfRangeException(
                nameof(knownLength),
                knownLength,
                "knownLength must be non-negative when specified.");
        }
        _leaveOpen = leaveOpen;
        _origin = stream.CanSeek ? stream.Position : 0;
        _knownLength = knownLength;
        _posLock = stream.CanSeek ? new SemaphoreSlim(1, 1) : null;
    }

    public bool SupportsRange => _stream.CanSeek;
    public bool HasKnownLength => _stream.CanSeek || _knownLength.HasValue;

    public ValueTask<long?> GetLengthAsync(CancellationToken ct)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ct.ThrowIfCancellationRequested();
        if (_stream.CanSeek)
        {
            return ValueTask.FromResult<long?>(_stream.Length - _origin);
        }
        return ValueTask.FromResult(_knownLength);
    }

    public ValueTask<int> ReadForwardAsync(Memory<byte> dst, CancellationToken ct)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        return _stream.ReadAsync(dst, ct);
    }

    public async ValueTask<int> ReadAtAsync(long offset, Memory<byte> dst, CancellationToken ct)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        if (offset < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(offset), offset, "offset must be non-negative.");
        }
        if (!_stream.CanSeek || _posLock is null)
        {
            throw new NotSupportedException("Underlying Stream does not support seeking.");
        }
        await _posLock.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
            _stream.Seek(_origin + offset, SeekOrigin.Begin);
            return await _stream.ReadAsync(dst, ct).ConfigureAwait(false);
        }
        finally
        {
            _posLock.Release();
        }
    }

    public async ValueTask DisposeAsync()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        // Intentionally do not dispose _posLock: SemaphoreSlim holds no OS kernel handle unless
        // AvailableWaitHandle is touched, and leaving it alive prevents ObjectDisposedException
        // races in an in-flight ReadAtAsync's finally { _posLock.Release(); } block.
        if (!_leaveOpen)
        {
            await _stream.DisposeAsync().ConfigureAwait(false);
        }
    }
}

/// <summary>
/// Incremental <see cref="Stream"/> output adapter supporting origin-relative seek/patch/restore.
/// </summary>
public sealed class StreamOutputAdapter : IMediaOutputAdapter
{
    private readonly Stream _stream;
    private readonly bool _leaveOpen;
    private readonly long _origin;
    private long _endPos;

    public StreamOutputAdapter(Stream stream, bool leaveOpen = true)
    {
        _stream = stream ?? throw new ArgumentNullException(nameof(stream));
        _leaveOpen = leaveOpen;
        _origin = stream.CanSeek ? stream.Position : 0;
        _endPos = _origin;
    }

    public bool SupportsPatch => _stream.CanSeek;
    public bool IsIncremental => true;

    public async ValueTask WriteAppendAsync(ReadOnlyMemory<byte> chunk, CancellationToken ct)
    {
        if (_stream.CanSeek && _stream.Position != _endPos)
        {
            _stream.Seek(_endPos, SeekOrigin.Begin);
        }
        await _stream.WriteAsync(chunk, ct).ConfigureAwait(false);
        _endPos += chunk.Length;
    }

    public async ValueTask WritePatchAsync(long offset, ReadOnlyMemory<byte> chunk, CancellationToken ct)
    {
        if (!_stream.CanSeek)
        {
            throw new NotSupportedException("Underlying Stream does not support seek-back patching.");
        }
        _stream.Seek(_origin + offset, SeekOrigin.Begin);
        try
        {
            await _stream.WriteAsync(chunk, ct).ConfigureAwait(false);
        }
        finally
        {
            _stream.Seek(_endPos, SeekOrigin.Begin);
        }
    }

    public ValueTask FlushAsync(CancellationToken ct) => new(_stream.FlushAsync(ct));
    public ValueTask CommitAsync() => ValueTask.CompletedTask;
    public ValueTask RollbackAsync() => ValueTask.CompletedTask;

    public async ValueTask DisposeAsync()
    {
        if (!_leaveOpen)
        {
            await _stream.DisposeAsync().ConfigureAwait(false);
        }
    }
}
