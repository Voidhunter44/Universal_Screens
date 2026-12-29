package com.universalsim.extender

import android.media.MediaCodec
import android.media.MediaFormat
import android.view.Surface
import java.nio.ByteBuffer

/**
 * Annex-B H.264/HEVC → [Surface] via `MediaCodec`. Construct on a Start event
 * (passing the Annex-B parameter sets as `csd`), then feed each frame.
 *
 * Scaffold: the dequeue loop here is intentionally simple (synchronous, render
 * immediately). For production, prefer the async `MediaCodec.Callback` and pace
 * presentation with the frame PTS. Needs on-device testing.
 */
class VideoDecoder(
    width: Int,
    height: Int,
    codecTag: Int,
    csd: ByteArray,
    surface: Surface,
) {
    private val codec: MediaCodec
    private val info = MediaCodec.BufferInfo()

    init {
        val mime = if (codecTag == 1) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val format = MediaFormat.createVideoFormat(mime, width, height)
        // csd-0 carries the Annex-B parameter sets (SPS/PPS for H.264).
        format.setByteBuffer("csd-0", ByteBuffer.wrap(csd))
        // Without these some decoders sit on a few frames before showing any.
        format.setInteger("low-latency", 1)
        format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        codec = MediaCodec.createDecoderByType(mime)
        codec.configure(format, surface, null, 0)
        codec.start()
    }

    /** Queue one Annex-B access unit and show the newest decoded frame. */
    fun decode(annexB: ByteArray, ptsUs: Long) {
        // Dropping a frame here smears the picture until the next keyframe, so
        // make room by draining output and try again.
        var inIndex = codec.dequeueInputBuffer(10_000)
        var tries = 0
        while (inIndex < 0 && tries++ < 20) {
            drain(0)
            inIndex = codec.dequeueInputBuffer(10_000)
        }
        if (inIndex >= 0) {
            val buffer = codec.getInputBuffer(inIndex)!!
            buffer.clear()
            buffer.put(annexB)
            codec.queueInputBuffer(inIndex, 0, annexB.size, ptsUs, 0)
        }
        // Wait a moment, or this frame isn't shown until the next one arrives.
        drain(8_000)
    }

    private fun drain(timeoutUs: Long) {
        var newest = -1
        var outIndex = codec.dequeueOutputBuffer(info, timeoutUs)
        while (outIndex != MediaCodec.INFO_TRY_AGAIN_LATER) {
            if (outIndex >= 0) {
                if (newest >= 0) codec.releaseOutputBuffer(newest, false)
                newest = outIndex
            }
            outIndex = codec.dequeueOutputBuffer(info, 0)
        }
        if (newest >= 0) codec.releaseOutputBuffer(newest, true)
    }

    fun release() {
        try {
            codec.stop()
        } catch (_: Exception) {
        }
        codec.release()
    }
}
