/* Samples retain the V4L2 capture pool buffer until the Vulkan sampling fence
 * completes. Pixel memory is never mapped or converted on the CPU. */
#include <gst/app/gstappsink.h>
#include <gst/video/video.h>
#include <gst/video/video-info-dma.h>
#include <gst/allocators/gstdmabuf.h>
#include <drm_fourcc.h>
#include <stdint.h>
#include <string.h>

typedef struct {
    GstElement *playbin;
    GstAppSink *sink;
    GstBus *bus;
    gboolean playing, ended, failed, buffering;
    gint64 position, duration, next_query;
    gchar error[1024];
    gchar decoder[128], decoder_device[256];
    gboolean hardware_decoder;
} CinemaMedia;

typedef struct {
    GstSample *sample;
} CinemaSample;

typedef struct {
    int32_t fd;
    uint32_t stride;
    uint64_t offset;
} CinemaPlane;

typedef struct {
    CinemaSample *sample;
    uint32_t width, height;
    uint32_t fourcc;
    uint64_t modifier;
    CinemaPlane planes[2];
    uint32_t matrix, full_range, chroma_cosited, transfer, primaries;
    double display_aspect;
    double position, duration;
    int32_t playing, ended;
    const char *error;
    const char *decoder;
    const char *decoder_device;
    int32_t hardware_decoder;
} CinemaUpdate;

int cinema_gst_init(char *message, size_t size) {
    GError *error = NULL;
    if (gst_init_check(NULL, NULL, &error))
        return 1;
    g_strlcpy(message, error ? error->message : "GStreamer initialization failed", size);
    g_clear_error(&error);
    return 0;
}

void cinema_media_free(CinemaMedia *m) {
    if (!m)
        return;
    if (m->playbin) {
        /* A paused appsink retains its preroll sample. Flush it before the
         * V4L2 decoder deactivates its pool, or close waits on that buffer. */
        gst_element_send_event(m->playbin, gst_event_new_flush_start());
        gst_element_set_state(m->playbin, GST_STATE_NULL);
    }
    gst_clear_object(&m->bus);
    gst_clear_object(&m->playbin);
    gst_clear_object(&m->sink);
    g_free(m);
}

/* Reject software video decoders before they can be instantiated. Audio keeps
 * playbin's original clock/sink selection and is not filtered. */
static gint select_decoder(GstElement *bin, GstPad *pad, GstCaps *caps,
                           GstElementFactory *factory, gpointer data) {
    (void)bin; (void)pad; (void)caps; (void)data;
    const gchar *klass = gst_element_factory_get_metadata(factory, GST_ELEMENT_METADATA_KLASS);
    const gchar *name = gst_plugin_feature_get_name(GST_PLUGIN_FEATURE(factory));
    if (klass && strstr(klass, "Decoder") && strstr(klass, "Video"))
        return g_str_has_prefix(name, "v4l2") && strstr(klass, "Hardware") ? 0 : 2;
    return 0;
}

static void configure_element(GstElement *playbin, GstElement *element, gpointer data) {
    (void)playbin; (void)data;
    if (g_signal_lookup("autoplug-select", G_OBJECT_TYPE(element)))
        g_signal_connect(element, "autoplug-select", G_CALLBACK(select_decoder), NULL);
    GParamSpec *capture = g_object_class_find_property(G_OBJECT_GET_CLASS(element), "capture-io-mode");
    if (capture && G_TYPE_IS_ENUM(G_PARAM_SPEC_VALUE_TYPE(capture))) {
        GEnumClass *values = g_type_class_ref(G_PARAM_SPEC_VALUE_TYPE(capture));
        GEnumValue *dmabuf = g_enum_get_value_by_nick(values, "dmabuf");
        if (dmabuf)
            g_object_set(element, "capture-io-mode", dmabuf->value, NULL);
        else
            GST_ELEMENT_ERROR(element, RESOURCE, SETTINGS,
                ("V4L2 capture-io-mode lacks dmabuf"), (NULL));
        g_type_class_unref(values);
    }
}

static gboolean propose_allocation(GstAppSink *sink, GstQuery *query, gpointer data) {
    (void)sink; (void)data;
    /* V4L2 pool buffers carry padded strides/offsets in GstVideoMeta. Declaring
     * that metadata support is part of the zero-copy ALLOCATION handshake. */
    gst_query_add_allocation_meta(query, GST_VIDEO_META_API_TYPE, NULL);
    return TRUE;
}

CinemaMedia *cinema_media_open(const char *filename, double volume, char *message, size_t size) {
    GError *error = NULL;
    gchar *uri = gst_filename_to_uri(filename, &error);
    if (!uri) {
        g_strlcpy(message, error ? error->message : "Invalid local file path", size);
        g_clear_error(&error);
        return NULL;
    }
    CinemaMedia *m = g_new0(CinemaMedia, 1);
    m->duration = -1;
    m->playbin = gst_element_factory_make("playbin", NULL);
    m->sink = GST_APP_SINK(gst_element_factory_make("appsink", NULL));
    if (!m->playbin || !m->sink) {
        g_strlcpy(message, "GStreamer needs the playbin and appsink plugins", size);
        goto fail;
    }
    gst_object_ref_sink(m->playbin);
    gst_object_ref_sink(m->sink);
    GstCaps *caps = gst_caps_from_string(
        "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,interlace-mode=progressive");
    g_signal_connect(m->playbin, "element-setup", G_CALLBACK(configure_element), NULL);
    g_signal_connect(m->sink, "propose-allocation", G_CALLBACK(propose_allocation), NULL);
    /* GStreamer's clock schedules displayed video against audio. A stalled HMD
     * never accumulates a backlog of full-resolution decoded frames. */
    g_object_set(m->sink, "caps", caps, "max-buffers", 1u, "drop", TRUE,
                 "sync", TRUE, "wait-on-eos", FALSE, "enable-last-sample", FALSE, "emit-signals", TRUE, NULL);
    gst_caps_unref(caps);
    g_object_set(m->playbin, "uri", uri, "video-sink", m->sink, "volume", volume, NULL);
    const gchar *audio_name = g_getenv("XR_CINEMA_AUDIO_SINK");
    if (audio_name && *audio_name) {
        GstElement *audio = gst_element_factory_make(audio_name, NULL);
        if (!audio) {
            g_snprintf(message, size, "Audio sink plugin unavailable: %s", audio_name);
            goto fail;
        }
        gst_object_ref_sink(audio);
        /* Some non-base sinks choose their own internal audio sink. */
        if (g_object_class_find_property(G_OBJECT_GET_CLASS(audio), "sync"))
            g_object_set(audio, "sync", TRUE, NULL);
        g_object_set(m->playbin, "audio-sink", audio, NULL);
        gst_object_unref(audio);
    }
    m->bus = gst_element_get_bus(m->playbin);
    if (gst_element_set_state(m->playbin, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
        g_strlcpy(message, "GStreamer could not start playback", size);
        goto fail;
    }
    m->playing = TRUE;
    g_free(uri);
    return m;
fail:
    g_free(uri);
    cinema_media_free(m);
    return NULL;
}

int cinema_media_seek(CinemaMedia *m, int64_t position) {
    if (m->failed)
        return 0;
    if (m->duration >= 0)
        position = MIN(position, m->duration);
    if (!gst_element_seek_simple(m->playbin, GST_FORMAT_TIME,
                                 GST_SEEK_FLAG_FLUSH | GST_SEEK_FLAG_ACCURATE, position))
        return 0;
    m->ended = FALSE;
    m->position = position;
    m->next_query = 0;
    return 1;
}

int cinema_media_set_playing(CinemaMedia *m, int playing, double *position,
                             char *message, size_t size) {
    if (m->failed) {
        g_strlcpy(message, m->error, size);
        return 0;
    }
    if (playing && m->ended && !cinema_media_seek(m, 0)) {
        g_strlcpy(message, "Cannot seek to the start for replay", size);
        return 0;
    }
    GstState state = playing && !m->buffering ? GST_STATE_PLAYING : GST_STATE_PAUSED;
    if (gst_element_set_state(m->playbin, state) == GST_STATE_CHANGE_FAILURE) {
        g_snprintf(message, size, "GStreamer rejected playback state %s", gst_element_state_get_name(state));
        return 0;
    }
    if (!playing) {
        GstState actual, pending;
        GstStateChangeReturn result = gst_element_get_state(m->playbin, &actual, &pending, 4 * GST_SECOND);
        if (result != GST_STATE_CHANGE_SUCCESS || actual != GST_STATE_PAUSED) {
            g_snprintf(message, size, "Pause did not complete: result=%d state=%s pending=%s",
                       result, gst_element_state_get_name(actual), gst_element_state_get_name(pending));
            return 0;
        }
    }
    gint64 now;
    if (!gst_element_query_position(m->playbin, GST_FORMAT_TIME, &now) || now < 0) {
        g_strlcpy(message, "Cannot query playback position after state change", size);
        return 0;
    }
    m->position = now;
    *position = (double)now / GST_SECOND;
    m->playing = playing;
    m->next_query = 0;
    return 1;
}

void cinema_media_set_volume(CinemaMedia *m, double volume) {
    g_object_set(m->playbin, "volume", volume, NULL);
}

void cinema_sample_free(CinemaSample *frame) {
    gst_sample_unref(frame->sample);
    g_free(frame);
}

static void fail_media(CinemaMedia *m, CinemaUpdate *out, const char *reason) {
    g_strlcpy(m->error, reason, sizeof(m->error));
    out->error = m->error;
    m->playing = FALSE;
    m->failed = TRUE;
    /* The application still owns its preceding frame. Pause here; the Rust
     * owner releases that sample before tearing down the capture pool. */
    gst_element_set_state(m->playbin, GST_STATE_PAUSED);
}

static void handle_bus(CinemaMedia *m, CinemaUpdate *out) {
    GstMessage *message;
    while (!m->failed && (message = gst_bus_pop(m->bus))) {
        switch (GST_MESSAGE_TYPE(message)) {
        case GST_MESSAGE_ERROR: {
            GError *error = NULL;
            gchar *debug = NULL;
            gst_message_parse_error(message, &error, &debug);
            g_printerr("XR_CINEMA_MEDIA_ERROR source=%s message=%s debug=%s\n",
                       GST_OBJECT_NAME(GST_MESSAGE_SRC(message)),
                       error ? error->message : "unknown", debug ? debug : "none");
            fail_media(m, out, error ? error->message : "GStreamer playback error");
            g_free(debug);
            g_clear_error(&error);
            break;
        }
        case GST_MESSAGE_EOS:
            m->playing = FALSE;
            m->ended = TRUE;
            gst_element_set_state(m->playbin, GST_STATE_PAUSED);
            m->next_query = 0;
            break;
        case GST_MESSAGE_BUFFERING: {
            gint percent = 0;
            gst_message_parse_buffering(message, &percent);
            m->buffering = percent < 100;
            if (m->playing)
                gst_element_set_state(m->playbin, m->buffering ? GST_STATE_PAUSED : GST_STATE_PLAYING);
            break;
        }
        case GST_MESSAGE_CLOCK_LOST:
            if (m->playing && !m->buffering) {
                gst_element_set_state(m->playbin, GST_STATE_PAUSED);
                gst_element_set_state(m->playbin, GST_STATE_PLAYING);
            }
            break;
        case GST_MESSAGE_DURATION_CHANGED:
            m->duration = -1;
            m->next_query = 0;
            break;
        case GST_MESSAGE_ASYNC_DONE:
            if (GST_MESSAGE_SRC(message) == GST_OBJECT(m->playbin)) {
                gint videos = 0;
                g_object_get(m->playbin, "n-video", &videos, NULL);
                if (videos == 0)
                    fail_media(m, out, "The file has no decodable video stream");
                m->next_query = 0;
            }
            break;
        default:
            break;
        }
        gst_message_unref(message);
    }
}

static void pull_frame(CinemaMedia *m, CinemaUpdate *out) {
    /* try_pull_sample clears appsink's preroll reference even when its queue
     * is empty. Read the preroll directly after a paused seek. */
    GstSample *sample = !m->playing && !m->ended
        ? gst_app_sink_try_pull_preroll(m->sink, 0)
        : gst_app_sink_try_pull_sample(m->sink, 0);
    if (!sample)
        return;
    GstVideoInfoDmaDrm drm;
    gst_video_info_dma_drm_init(&drm);
    GstCaps *caps = gst_sample_get_caps(sample);
    GstBuffer *buffer = gst_sample_get_buffer(sample);
    GstVideoMeta *meta = buffer ? gst_buffer_get_video_meta(buffer) : NULL;
    if (!caps || !buffer || !meta || !gst_video_is_dma_drm_caps(caps) ||
        !gst_video_info_dma_drm_from_caps(&drm, caps) || drm.drm_fourcc != DRM_FORMAT_NV12 ||
        meta->n_planes != 2 || meta->width != (guint)drm.vinfo.width ||
        meta->height != (guint)drm.vinfo.height || drm.vinfo.width <= 0 || drm.vinfo.height <= 0) {
        gst_sample_unref(sample);
        fail_media(m, out, "V4L2 output must be NV12 DMA_DRM with two-plane GstVideoMeta");
        return;
    }
    const GstVideoColorimetry *color = &drm.vinfo.colorimetry;
    switch (color->primaries) {
    case GST_VIDEO_COLOR_PRIMARIES_BT709:
    case GST_VIDEO_COLOR_PRIMARIES_SMPTE170M:
        out->primaries = color->primaries;
        break;
    default: {
        gchar reason[160];
        g_snprintf(reason, sizeof(reason), "NV12 primaries have no implemented GPU mapping: GStreamer=%u ISO=%u",
                   color->primaries, gst_video_color_primaries_to_iso(color->primaries));
        gst_sample_unref(sample);
        fail_media(m, out, reason);
        return;
    }
    }
    switch (color->matrix) {
    case GST_VIDEO_COLOR_MATRIX_BT601: out->matrix = 0; break;
    case GST_VIDEO_COLOR_MATRIX_BT709: out->matrix = 1; break;
    case GST_VIDEO_COLOR_MATRIX_BT2020: out->matrix = 2; break;
    default:
        gst_sample_unref(sample);
        fail_media(m, out, "NV12 output has no supported YCbCr color matrix");
        return;
    }
    switch (color->transfer) {
    case GST_VIDEO_TRANSFER_BT709:
    case GST_VIDEO_TRANSFER_BT601:
    case GST_VIDEO_TRANSFER_BT2020_10:
        out->transfer = 1; break;
    case GST_VIDEO_TRANSFER_SRGB: out->transfer = 2; break;
    default:
        gst_sample_unref(sample);
        fail_media(m, out, "NV12 transfer function requires an explicit supported SDR mapping");
        return;
    }
    if (color->range != GST_VIDEO_COLOR_RANGE_0_255 && color->range != GST_VIDEO_COLOR_RANGE_16_235) {
        gst_sample_unref(sample);
        fail_media(m, out, "NV12 output has no declared color range");
        return;
    }
    if (drm.vinfo.chroma_site != GST_VIDEO_CHROMA_SITE_MPEG2 &&
        drm.vinfo.chroma_site != GST_VIDEO_CHROMA_SITE_JPEG) {
        gst_sample_unref(sample);
        fail_media(m, out, "NV12 output requires MPEG2 or JPEG chroma siting");
        return;
    }
    out->full_range = color->range == GST_VIDEO_COLOR_RANGE_0_255;
    out->chroma_cosited = drm.vinfo.chroma_site == GST_VIDEO_CHROMA_SITE_MPEG2;
    for (guint p = 0; p < 2; ++p) {
        guint index, count;
        gsize skip, memory_offset, maximum;
        guint rows = p == 0 ? meta->height : (meta->height + 1) / 2;
        guint row_bytes = p == 0 ? meta->width : ((meta->width + 1) / 2) * 2;
        gsize span = meta->stride[p] > 0 ? (gsize)(rows - 1) * meta->stride[p] + row_bytes : 0;
        if (meta->stride[p] < (gint)row_bytes ||
            !gst_buffer_find_memory(buffer, meta->offset[p], span, &index, &count, &skip) || count != 1) {
            gst_sample_unref(sample);
            fail_media(m, out, "NV12 plane has no DMA-BUF memory or a non-positive stride");
            return;
        }
        GstMemory *memory = gst_buffer_peek_memory(buffer, index);
        if (!gst_is_dmabuf_memory(memory)) {
            gst_sample_unref(sample);
            fail_media(m, out, "V4L2 returned CPU memory instead of DMA-BUF");
            return;
        }
        gst_memory_get_sizes(memory, &memory_offset, &maximum);
        out->planes[p].fd = gst_dmabuf_memory_get_fd(memory);
        out->planes[p].offset = memory_offset + skip;
        out->planes[p].stride = meta->stride[p];
    }
    CinemaSample *frame = g_new0(CinemaSample, 1);
    frame->sample = sample;
    out->sample = frame;
    out->width = drm.vinfo.width;
    out->height = drm.vinfo.height;
    out->fourcc = drm.drm_fourcc;
    out->modifier = drm.drm_modifier;
    if (!m->decoder[0])
        g_printerr("XR_CINEMA_NV12_EXPORT modifier=0x%016" G_GINT64_MODIFIER "x "
                   "width=%u height=%u primaries=%u transfer=%u matrix=%u fd0=%d offset0=%" G_GUINT64_FORMAT " stride0=%u "
                   "fd1=%d offset1=%" G_GUINT64_FORMAT " stride1=%u\n",
                   out->modifier, out->width, out->height, color->primaries, color->transfer, color->matrix,
                   out->planes[0].fd, out->planes[0].offset, out->planes[0].stride,
                   out->planes[1].fd, out->planes[1].offset, out->planes[1].stride);
    out->display_aspect = (double)out->width / out->height;
    if (drm.vinfo.par_n > 0 && drm.vinfo.par_d > 0)
        out->display_aspect *= (double)drm.vinfo.par_n / drm.vinfo.par_d;
}

static void describe_decoder(CinemaMedia *m) {
    GstIterator *iterator = gst_bin_iterate_recurse(GST_BIN(m->playbin));
    GValue item = G_VALUE_INIT;
    gboolean done = FALSE;
    while (!done) {
        switch (gst_iterator_next(iterator, &item)) {
        case GST_ITERATOR_OK: {
            GstElement *element = g_value_get_object(&item);
            GstElementFactory *factory = gst_element_get_factory(element);
            const gchar *klass = factory ? gst_element_factory_get_metadata(
                factory, GST_ELEMENT_METADATA_KLASS) : NULL;
            if (klass && strstr(klass, "Decoder") && strstr(klass, "Video")) {
                g_strlcpy(m->decoder, gst_plugin_feature_get_name(GST_PLUGIN_FEATURE(factory)),
                          sizeof(m->decoder));
                m->hardware_decoder = strstr(klass, "Hardware") != NULL;
                GParamSpec *device = g_object_class_find_property(G_OBJECT_GET_CLASS(element), "device");
                if (device && (device->flags & G_PARAM_READABLE) &&
                    G_PARAM_SPEC_VALUE_TYPE(device) == G_TYPE_STRING) {
                    gchar *path = NULL;
                    g_object_get(element, "device", &path, NULL);
                    g_strlcpy(m->decoder_device, path ? path : "", sizeof(m->decoder_device));
                    g_free(path);
                }
                g_printerr("XR_CINEMA_DECODER factory=%s hardware=%d device=%s\n",
                           m->decoder, m->hardware_decoder, m->decoder_device);
                done = TRUE;
            }
            g_value_reset(&item);
            break;
        }
        case GST_ITERATOR_RESYNC:
            gst_iterator_resync(iterator);
            break;
        default:
            done = TRUE;
            break;
        }
    }
    if (G_VALUE_TYPE(&item))
        g_value_unset(&item);
    gst_iterator_free(iterator);
}

void cinema_media_poll(CinemaMedia *m, CinemaUpdate *out) {
    memset(out, 0, sizeof(*out));
    handle_bus(m, out);
    if (!m->failed)
        pull_frame(m, out);
    if (out->sample && !m->decoder[0])
        describe_decoder(m);
    out->decoder = m->decoder[0] ? m->decoder : NULL;
    out->decoder_device = m->decoder_device[0] ? m->decoder_device : NULL;
    out->hardware_decoder = m->hardware_decoder;
    gint64 now = g_get_monotonic_time();
    if (!m->failed && now >= m->next_query) {
        gint64 ns;
        if (gst_element_query_position(m->playbin, GST_FORMAT_TIME, &ns) && ns >= 0)
            m->position = ns;
        if (m->duration < 0 && gst_element_query_duration(m->playbin, GST_FORMAT_TIME, &ns) && ns >= 0)
            m->duration = ns;
        if (m->ended && m->duration >= 0)
            m->position = m->duration;
        m->next_query = now + 100 * G_TIME_SPAN_MILLISECOND;
    }
    out->position = (double)m->position / GST_SECOND;
    out->duration = (double)m->duration / GST_SECOND;
    out->playing = m->playing;
    out->ended = m->ended;
}
