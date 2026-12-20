// Keep version-dependent FFmpeg structs on the C side of the Rust binding.
#include <libavformat/avformat.h>
#include <libavutil/time.h>

static int expired(void *start) {
    return av_gettime_relative() - *(int64_t *)start > 5000000;
}

int64_t annatarr_duration(const char *path) {
    int64_t start = av_gettime_relative(), seconds = 0;
    AVFormatContext *ctx = avformat_alloc_context();
    if (!ctx) return 0;
    ctx->interrupt_callback = (AVIOInterruptCB){expired, &start};
    AVDictionary *opts = NULL;
    // Do not follow playlists, network URLs or external media references.
    if (av_dict_set(&opts, "protocol_whitelist", "file", 0) < 0 ||
        av_dict_set(&opts, "format_whitelist",
            "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,mpeg,mpegts,asf,flv,ogg,rm", 0) < 0)
        goto done;
    if (avformat_open_input(&ctx, path, NULL, &opts) < 0) goto done;
    if (ctx->duration <= 0) avformat_find_stream_info(ctx, NULL);
    if (ctx->duration > 0 && av_find_best_stream(ctx, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0) >= 0)
        seconds = av_rescale(ctx->duration, 1, AV_TIME_BASE);
done:
    av_dict_free(&opts);
    avformat_close_input(&ctx);
    return seconds;
}
