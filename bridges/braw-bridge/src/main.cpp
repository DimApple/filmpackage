// braw-bridge: a small command-line helper that lets filmpack read Blackmagic RAW
// clips through Blackmagic's own SDK. filmpack never links the SDK itself; it runs
// this program and talks to it over stdout.
//
//   braw-bridge probe  <clip.braw> [--max-width N]
//       Prints one line of JSON: size, fps, frame count, start timecode, reel,
//       audio layout, the size frames will be decoded at, and all clip metadata.
//
//   braw-bridge frames <clip.braw> [--max-width N] [--pipeline auto|cpu|cuda|opencl|metal]
//                                  [--first F] [--count C]
//       Writes one line of JSON (width, height, pixel format, pipeline used),
//       then raw rgb48le frames back to back on stdout.
//
//   braw-bridge audio  <clip.braw>
//       Writes the clip's audio as raw little-endian PCM on stdout.
//
//   braw-bridge version
//
// Exit codes: 0 ok, 1 usage, 2 SDK could not be loaded, 3 clip error, 4 decode error.

#include "platform.h"

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cmath>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <iostream>
#include <map>
#include <mutex>
#include <optional>
#include <sstream>
#include <string>
#include <vector>

#if defined(_WIN32)
  #include <fcntl.h>
  #include <io.h>
#endif

#ifndef BRAW_BRIDGE_VERSION
#define BRAW_BRIDGE_VERSION "0.3.0"
#endif

using namespace bridge;

namespace {

// ---------------------------------------------------------------- utilities

[[noreturn]] void die(int code, const std::string& msg) {
    std::fprintf(stderr, "braw-bridge: %s\n", msg.c_str());
    std::fflush(stderr);
    std::exit(code);
}

std::string json_escape(const std::string& s) {
    std::string out;
    out.reserve(s.size() + 2);
    out.push_back('"');
    for (unsigned char c : s) {
        switch (c) {
            case '"': out += "\\\""; break;
            case '\\': out += "\\\\"; break;
            case '\n': out += "\\n"; break;
            case '\r': out += "\\r"; break;
            case '\t': out += "\\t"; break;
            default:
                if (c < 0x20) {
                    char buf[8];
                    std::snprintf(buf, sizeof buf, "\\u%04x", c);
                    out += buf;
                } else {
                    out.push_back(static_cast<char>(c));
                }
        }
    }
    out.push_back('"');
    return out;
}

std::string json_number(double v) {
    if (!std::isfinite(v)) return "null";
    std::ostringstream os;
    os.precision(9);
    os << v;
    return os.str();
}

void set_binary_stdout() {
#if defined(_WIN32)
    _setmode(_fileno(stdout), _O_BINARY);
#endif
}

void write_all(const void* data, size_t len) {
    const auto* p = static_cast<const unsigned char*>(data);
    while (len > 0) {
        const size_t n = std::fwrite(p, 1, len, stdout);
        if (n == 0) die(4, "writing to stdout failed (did the reader exit?)");
        p += n;
        len -= n;
    }
}

std::string hr_text(HRESULT hr) {
    char buf[32];
    std::snprintf(buf, sizeof buf, "0x%08X", static_cast<unsigned>(hr));
    return buf;
}

// ------------------------------------------------------------- SDK loading

IBlackmagicRawFactory* load_factory() {
    // 1. An explicit folder from the environment.
    if (const char* dir = std::getenv("BRAW_SDK_LIB_DIR"); dir && *dir) {
        InString path(dir);
        if (auto* f = CreateBlackmagicRawFactoryInstanceFromPath(path)) return f;
        std::fprintf(stderr, "braw-bridge: BRAW_SDK_LIB_DIR=%s did not contain a usable SDK library\n", dir);
    }
    // 2. Next to this executable (BlackmagicRawAPI/ sub-folder, then the folder itself),
    //    then the system library path. This is how a shipped filmpack finds it.
    if (auto* f = CreateBlackmagicRawFactoryInstance()) return f;
#ifdef BRAW_DEFAULT_LIB_DIR
    // 3. The SDK this binary was built against.
    {
        InString path(BRAW_DEFAULT_LIB_DIR);
        if (auto* f = CreateBlackmagicRawFactoryInstanceFromPath(path)) return f;
    }
#endif
    return nullptr;
}

// --------------------------------------------------------- variant -> JSON

std::optional<std::string> variant_json(NativeVariant& v) {
#if defined(_WIN32)
    switch (v.vt) {
        case VT_UI1: return std::to_string(v.bVal);
        case VT_I2: return std::to_string(v.iVal);
        case VT_UI2: return std::to_string(v.uiVal);
        case VT_I4: return std::to_string(v.lVal);
        case VT_UI4: return std::to_string(v.ulVal);
        case VT_INT: return std::to_string(v.intVal);
        case VT_UINT: return std::to_string(v.uintVal);
        case VT_R4: return json_number(v.fltVal);
        case VT_R8: return json_number(v.dblVal);
        case VT_BSTR: return json_escape(to_utf8(v.bstrVal));
        default: break;
    }
    if ((v.vt & VT_ARRAY) && v.parray) {
        VARTYPE et = VT_EMPTY;
        if (FAILED(SafeArrayGetVartype(v.parray, &et))) return std::nullopt;
        LONG lo = 0, hi = -1;
        SafeArrayGetLBound(v.parray, 1, &lo);
        SafeArrayGetUBound(v.parray, 1, &hi);
        void* data = nullptr;
        if (FAILED(SafeArrayAccessData(v.parray, &data))) return std::nullopt;
        std::string out = "[";
        for (LONG i = 0; i <= hi - lo; ++i) {
            if (i) out += ",";
            switch (et) {
                case VT_UI1: out += std::to_string(static_cast<uint8_t*>(data)[i]); break;
                case VT_I2: out += std::to_string(static_cast<int16_t*>(data)[i]); break;
                case VT_UI2: out += std::to_string(static_cast<uint16_t*>(data)[i]); break;
                case VT_I4: out += std::to_string(static_cast<int32_t*>(data)[i]); break;
                case VT_UI4: out += std::to_string(static_cast<uint32_t*>(data)[i]); break;
                case VT_R4: out += json_number(static_cast<float*>(data)[i]); break;
                case VT_R8: out += json_number(static_cast<double*>(data)[i]); break;
                default: out += "null"; break;
            }
        }
        SafeArrayUnaccessData(v.parray);
        return out + "]";
    }
    return std::nullopt;
#else
    switch (v.vt) {
        case blackmagicRawVariantTypeU8: return std::to_string(v.uiVal & 0xFF);
        case blackmagicRawVariantTypeS16: return std::to_string(v.iVal);
        case blackmagicRawVariantTypeU16: return std::to_string(v.uiVal);
        case blackmagicRawVariantTypeS32: return std::to_string(v.intVal);
        case blackmagicRawVariantTypeU32: return std::to_string(v.uintVal);
        case blackmagicRawVariantTypeFloat32: return json_number(v.fltVal);
        case blackmagicRawVariantTypeFloat64: return json_number(v.dblVal);
        case blackmagicRawVariantTypeString: return json_escape(v.bstrVal ? v.bstrVal : "");
        case blackmagicRawVariantTypeSafeArray: {
            SafeArray* a = v.parray;
            if (!a || !a->data) return std::nullopt;
            std::string out = "[";
            for (uint32_t i = 0; i < a->bounds.cElements; ++i) {
                if (i) out += ",";
                switch (a->variantType) {
                    case blackmagicRawVariantTypeU8: out += std::to_string(a->data[i]); break;
                    case blackmagicRawVariantTypeS16: out += std::to_string(reinterpret_cast<int16_t*>(a->data)[i]); break;
                    case blackmagicRawVariantTypeU16: out += std::to_string(reinterpret_cast<uint16_t*>(a->data)[i]); break;
                    case blackmagicRawVariantTypeS32: out += std::to_string(reinterpret_cast<int32_t*>(a->data)[i]); break;
                    case blackmagicRawVariantTypeU32: out += std::to_string(reinterpret_cast<uint32_t*>(a->data)[i]); break;
                    case blackmagicRawVariantTypeFloat32: out += json_number(reinterpret_cast<float*>(a->data)[i]); break;
                    case blackmagicRawVariantTypeFloat64: out += json_number(reinterpret_cast<double*>(a->data)[i]); break;
                    default: out += "null"; break;
                }
            }
            return out + "]";
        }
        default: return std::nullopt;
    }
#endif
}

std::optional<std::string> variant_string(NativeVariant& v) {
#if defined(_WIN32)
    if (v.vt == VT_BSTR) return to_utf8(v.bstrVal);
#else
    if (v.vt == blackmagicRawVariantTypeString) return std::string(v.bstrVal ? v.bstrVal : "");
#endif
    return std::nullopt;
}

// ------------------------------------------------------------------ options

struct Options {
    std::string command;
    std::string clip;
    uint32_t max_width = 0;            // 0 = full resolution
    std::string pipeline = "auto";
    uint64_t first = 0;
    std::optional<uint64_t> count;
};

uint64_t parse_u64(const std::string& flag, const std::string& v) {
    char* end = nullptr;
    errno = 0;
    const unsigned long long n = std::strtoull(v.c_str(), &end, 10);
    if (errno || !end || *end || v.empty() || v[0] == '-') die(1, flag + " needs a whole number, got '" + v + "'");
    return n;
}

Options parse_args(int argc, char** argv) {
    Options o;
    if (argc < 2) die(1, "usage: braw-bridge probe|frames|audio <clip.braw> [options]  (or: braw-bridge version)");
    o.command = argv[1];
    if (o.command == "version" || o.command == "--version") return o;
    if (o.command != "probe" && o.command != "frames" && o.command != "audio")
        die(1, "unknown command '" + o.command + "'");
    for (int i = 2; i < argc; ++i) {
        const std::string a = argv[i];
        auto value = [&]() -> std::string {
            if (i + 1 >= argc) die(1, a + " needs a value");
            return argv[++i];
        };
        if (a == "--max-width") o.max_width = static_cast<uint32_t>(std::min<uint64_t>(parse_u64(a, value()), 1u << 20));
        else if (a == "--pipeline") o.pipeline = value();
        else if (a == "--first") o.first = parse_u64(a, value());
        else if (a == "--count") o.count = parse_u64(a, value());
        else if (!a.empty() && a[0] == '-') die(1, "unknown option " + a);
        else if (o.clip.empty()) o.clip = a;
        else die(1, "more than one clip given");
    }
    if (o.clip.empty()) die(1, "no clip given");
    if (o.pipeline != "auto" && o.pipeline != "cpu" && o.pipeline != "cuda" && o.pipeline != "opencl" && o.pipeline != "metal")
        die(1, "--pipeline must be auto, cpu, cuda, opencl or metal");
    return o;
}

// Picks the smallest SDK decode scale whose width is still >= max_width.
struct Scale { BlackmagicRawResolutionScale value; uint32_t divisor; const char* name; };

Scale choose_scale(uint32_t width, uint32_t max_width) {
    static const Scale scales[] = {
        {blackmagicRawResolutionScaleEighth, 8, "eighth"},
        {blackmagicRawResolutionScaleQuarter, 4, "quarter"},
        {blackmagicRawResolutionScaleHalf, 2, "half"},
    };
    if (max_width == 0) return {blackmagicRawResolutionScaleFull, 1, "full"};
    for (const auto& s : scales)
        if (width / s.divisor >= max_width) return s;
    return {blackmagicRawResolutionScaleFull, 1, "full"};
}

// ---------------------------------------------------------------- callback

class Callback final : public IBlackmagicRawCallback {
public:
    // Settings applied to every frame once it has been read.
    BlackmagicRawResolutionScale scale = blackmagicRawResolutionScaleFull;
    IBlackmagicRawResourceManager* resources = nullptr;   // for copying GPU frames back

    std::mutex mu;
    std::condition_variable cv;
    std::map<uint64_t, std::vector<uint8_t>> ready;       // finished frames by index
    uint32_t out_width = 0, out_height = 0;
    std::string error;

    void fail(const std::string& msg) {
        std::lock_guard<std::mutex> lock(mu);
        if (error.empty()) error = msg;
        cv.notify_all();
    }

    void ReadComplete(IBlackmagicRawJob* job, HRESULT result, IBlackmagicRawFrame* frame) override {
        void* user = nullptr;
        job->GetUserData(&user);
        const auto index = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(user));
        if (FAILED(result)) return fail("reading frame " + std::to_string(index) + " failed (" + hr_text(result) + ")");
        Ptr<IBlackmagicRawJob> decode;
        if (FAILED(result = frame->SetResolutionScale(scale)) ||
            FAILED(result = frame->SetResourceFormat(blackmagicRawResourceFormatRGBU16)) ||
            FAILED(result = frame->CreateJobDecodeAndProcessFrame(nullptr, nullptr, decode.out())) ||
            FAILED(result = decode->SetUserData(user)) ||
            FAILED(result = decode->Submit()))
            return fail("starting decode of frame " + std::to_string(index) + " failed (" + hr_text(result) + ")");
        // The SDK holds its own reference to a submitted job; ours is released here.
    }

    void ProcessComplete(IBlackmagicRawJob* job, HRESULT result, IBlackmagicRawProcessedImage* image) override {
        void* user = nullptr;
        job->GetUserData(&user);
        const auto index = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(user));
        if (FAILED(result)) return fail("decoding frame " + std::to_string(index) + " failed (" + hr_text(result) + ")");

        uint32_t w = 0, h = 0, size = 0;
        void* resource = nullptr;
        BlackmagicRawResourceType type = blackmagicRawResourceTypeBufferCPU;
        BlackmagicRawResourceFormat format = blackmagicRawResourceFormatRGBU16;
        if (FAILED(image->GetWidth(&w)) || FAILED(image->GetHeight(&h)) || FAILED(image->GetResource(&resource)) ||
            FAILED(image->GetResourceType(&type)) || FAILED(image->GetResourceFormat(&format)) ||
            FAILED(image->GetResourceSizeBytes(&size)) || !resource)
            return fail("frame " + std::to_string(index) + ": could not read the decoded image");
        if (format != blackmagicRawResourceFormatRGBU16)
            return fail("frame " + std::to_string(index) + ": SDK returned an unexpected pixel format");
        const uint64_t expected = uint64_t(w) * h * 6;
        if (size < expected)
            return fail("frame " + std::to_string(index) + ": decoded image is smaller than width*height*6");

        std::vector<uint8_t> pixels(size);
        if (type == blackmagicRawResourceTypeBufferCPU) {
            std::memcpy(pixels.data(), resource, size);
        } else {
            void* context = nullptr;
            void* queue = nullptr;
            image->GetResourceContextAndCommandQueue(&context, &queue);
            if (!resources || FAILED(resources->CopyResource(context, queue, resource, type, pixels.data(),
                                                             blackmagicRawResourceTypeBufferCPU, size, false)))
                return fail("frame " + std::to_string(index) + ": copying the frame back from the GPU failed");
        }
        pixels.resize(static_cast<size_t>(expected));   // drop any trailing padding

        std::lock_guard<std::mutex> lock(mu);
        if (out_width == 0) { out_width = w; out_height = h; }
        if (w != out_width || h != out_height) {
            if (error.empty()) error = "frame size changed mid-clip";
        } else {
            ready.emplace(index, std::move(pixels));
        }
        cv.notify_all();
    }

    void ReadAudioComplete(IBlackmagicRawJob*, HRESULT, IBlackmagicRawAudioBuffer*) override {}
    void DecodeComplete(IBlackmagicRawJob*, HRESULT) override {}
    void TrimProgress(IBlackmagicRawJob*, float) override {}
    void TrimComplete(IBlackmagicRawJob*, HRESULT) override {}
    void SidecarMetadataParseWarning(IBlackmagicRawClip*, NativeString, uint32_t, NativeString) override {}
    void SidecarMetadataParseError(IBlackmagicRawClip*, NativeString, uint32_t, NativeString) override {}
    void PreparePipelineComplete(void*, HRESULT) override {}

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, LPVOID* out) override {
        if (!out) return E_POINTER;
        if (std::memcmp(&iid, &IID_IUnknown, sizeof(iid)) == 0 ||
            std::memcmp(&iid, &IID_IBlackmagicRawCallback, sizeof(iid)) == 0) {
            *out = static_cast<IBlackmagicRawCallback*>(this);
            AddRef();
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return ++m_refs; }
    ULONG STDMETHODCALLTYPE Release() override {
        const ULONG n = --m_refs;
        if (n == 0) delete this;
        return n;
    }

private:
    std::atomic<ULONG> m_refs{1};
};

// ------------------------------------------------------------- the session

struct Session {
    ComInit com;
    Ptr<IBlackmagicRawFactory> factory;
    Ptr<IBlackmagicRawPipelineDevice> device;   // must outlive the codec
    Ptr<IBlackmagicRaw> codec;
    Ptr<IBlackmagicRawClip> clip;
    std::string pipeline_name = "cpu";

    void open(const std::string& path, const std::string& want_pipeline, bool decoding) {
        factory = Ptr<IBlackmagicRawFactory>(load_factory());
        if (!factory)
            die(2, "could not load the Blackmagic RAW SDK library (libBlackmagicRawAPI / BlackmagicRawAPI.dll). "
                   "Put its 'BlackmagicRawAPI' folder next to braw-bridge or set BRAW_SDK_LIB_DIR.");
        if (decoding && want_pipeline != "cpu") pick_gpu(want_pipeline);
        if (FAILED(factory->CreateCodec(codec.out()))) die(2, "could not create the Blackmagic RAW codec");
        if (device) {
            Ptr<IBlackmagicRawConfiguration> config;
            if (FAILED(codec->QueryInterface(IID_IBlackmagicRawConfiguration, config.out_void())) ||
                FAILED(config->SetFromDevice(device.get()))) {
                std::fprintf(stderr, "braw-bridge: %s pipeline could not be configured, using the CPU\n", pipeline_name.c_str());
                device.reset();
                codec.reset();
                pipeline_name = "cpu";
                if (FAILED(factory->CreateCodec(codec.out()))) die(2, "could not create the Blackmagic RAW codec");
            }
        }
        InString native(path);
        const HRESULT hr = codec->OpenClip(native, clip.out());
        if (FAILED(hr)) die(3, "could not open '" + path + "' as a Blackmagic RAW clip (" + hr_text(hr) + ")");
    }

    // GPU first (the SDK lists GPU pipelines before the CPU, best device first);
    // anything that fails quietly falls back to the CPU.
    void pick_gpu(const std::string& want) {
        Ptr<IBlackmagicRawPipelineIterator> it;
        if (FAILED(factory->CreatePipelineIterator(blackmagicRawInteropNone, it.out())) || !it) return;
        do {
            BlackmagicRawPipeline p;
            if (FAILED(it->GetPipeline(&p)) || p == blackmagicRawPipelineCPU) continue;
            const char* name = p == blackmagicRawPipelineCUDA ? "cuda"
                             : p == blackmagicRawPipelineOpenCL ? "opencl"
                             : p == blackmagicRawPipelineMetal ? "metal" : "gpu";
            if (want != "auto" && want != name) continue;
            Ptr<IBlackmagicRawPipelineDeviceIterator> devices;
            if (FAILED(factory->CreatePipelineDeviceIterator(p, blackmagicRawInteropNone, devices.out())) || !devices) continue;
            Ptr<IBlackmagicRawPipelineDevice> d;
            if (FAILED(devices->CreateDevice(d.out())) || !d) continue;
            device = std::move(d);
            pipeline_name = name;
            return;
        } while (it->Next() == S_OK);
        if (want != "auto")
            std::fprintf(stderr, "braw-bridge: no %s device found, using the CPU\n", want.c_str());
    }

    std::string clip_string(const char* key) {
        NativeVariant v;
        variant_init(&v);
        std::string out;
        InString k(key);
        if (SUCCEEDED(clip->GetMetadata(k, &v)))
            if (auto s = variant_string(v)) out = *s;
        variant_clear(&v);
        return out;
    }
};

// ---------------------------------------------------------------- commands

int cmd_probe(const Options& o) {
    Session s;
    s.open(o.clip, "cpu", false);

    uint32_t w = 0, h = 0;
    float fps = 0;
    uint64_t frames = 0;
    if (FAILED(s.clip->GetWidth(&w)) || FAILED(s.clip->GetHeight(&h)) ||
        FAILED(s.clip->GetFrameRate(&fps)) || FAILED(s.clip->GetFrameCount(&frames)))
        die(3, "could not read the clip's basic properties");

    std::string timecode;
    {
        NativeString tc = nullptr;
        if (frames > 0 && SUCCEEDED(s.clip->GetTimecodeForFrame(0, &tc))) timecode = take_utf8(tc);
    }
    const Scale scale = choose_scale(w, o.max_width);

    std::string json = "{";
    json += "\"bridge_version\":" + json_escape(BRAW_BRIDGE_VERSION);
    json += ",\"width\":" + std::to_string(w);
    json += ",\"height\":" + std::to_string(h);
    json += ",\"fps\":" + json_number(fps);
    json += ",\"frame_count\":" + std::to_string(frames);
    json += ",\"timecode\":" + (timecode.empty() ? std::string("null") : json_escape(timecode));
    const std::string reel = s.clip_string("reel_name");
    json += ",\"reel_name\":" + (reel.empty() ? std::string("null") : json_escape(reel));
    {
        NativeString cam = nullptr;
        if (SUCCEEDED(s.clip->GetCameraType(&cam))) json += ",\"camera_type\":" + json_escape(borrow_utf8(cam));
    }
    json += ",\"decode_scale\":" + json_escape(scale.name);
    json += ",\"decode_width\":" + std::to_string(w / scale.divisor);
    json += ",\"decode_height\":" + std::to_string(h / scale.divisor);

    {
        Ptr<IBlackmagicRawClipAudio> audio;
        uint32_t bits = 0, channels = 0, rate = 0;
        uint64_t samples = 0;
        if (SUCCEEDED(s.clip->QueryInterface(IID_IBlackmagicRawClipAudio, audio.out_void())) && audio &&
            SUCCEEDED(audio->GetAudioBitDepth(&bits)) && SUCCEEDED(audio->GetAudioChannelCount(&channels)) &&
            SUCCEEDED(audio->GetAudioSampleRate(&rate)) && SUCCEEDED(audio->GetAudioSampleCount(&samples)) && channels > 0) {
            json += ",\"audio\":{\"channels\":" + std::to_string(channels) + ",\"sample_rate\":" + std::to_string(rate) +
                    ",\"bit_depth\":" + std::to_string(bits) + ",\"sample_count\":" + std::to_string(samples) + "}";
        } else {
            json += ",\"audio\":null";
        }
    }

    json += ",\"metadata\":{";
    {
        Ptr<IBlackmagicRawMetadataIterator> it;
        bool first = true;
        if (SUCCEEDED(s.clip->GetMetadataIterator(it.out())) && it) {
            NativeString key = nullptr;
            while (SUCCEEDED(it->GetKey(&key))) {
                NativeVariant v;
                variant_init(&v);
                if (SUCCEEDED(it->GetData(&v))) {
                    if (auto value = variant_json(v)) {
                        if (!first) json += ",";
                        first = false;
                        json += json_escape(borrow_utf8(key)) + ":" + *value;
                    }
                }
                variant_clear(&v);
                if (it->Next() != S_OK) break;
            }
        }
    }
    json += "}}\n";
    std::fputs(json.c_str(), stdout);
    return 0;
}

int cmd_frames(const Options& o) {
    set_binary_stdout();
    Session s;
    s.open(o.clip, o.pipeline, true);

    uint32_t w = 0, h = 0;
    uint64_t frames = 0;
    if (FAILED(s.clip->GetWidth(&w)) || FAILED(s.clip->GetHeight(&h)) || FAILED(s.clip->GetFrameCount(&frames)))
        die(3, "could not read the clip's basic properties");
    if (o.first > frames) die(1, "--first is past the end of the clip");
    const uint64_t end = o.count ? std::min<uint64_t>(frames, o.first + *o.count) : frames;

    auto* cb = new Callback;
    Ptr<IBlackmagicRawCallback> cb_ref(cb);
    cb->scale = choose_scale(w, o.max_width).value;
    Ptr<IBlackmagicRawResourceManager> resources;
    {
        Ptr<IBlackmagicRawConfigurationEx> ex;
        if (SUCCEEDED(s.codec->QueryInterface(IID_IBlackmagicRawConfigurationEx, ex.out_void())) && ex)
            ex->GetResourceManager(resources.out());
        cb->resources = resources.get();
    }
    if (FAILED(s.codec->SetCallback(cb))) die(4, "could not register the decode callback");

    // Keep a few frames in flight so the decoder stays busy, but hand them out in order.
    const uint64_t depth = 4;
    uint64_t next_submit = o.first, next_write = o.first;
    bool header_written = false;

    auto submit = [&](uint64_t index) {
        Ptr<IBlackmagicRawJob> job;
        HRESULT hr = s.clip->CreateJobReadFrame(index, job.out());
        if (SUCCEEDED(hr)) hr = job->SetUserData(reinterpret_cast<void*>(static_cast<uintptr_t>(index)));
        if (SUCCEEDED(hr)) hr = job->Submit();
        if (FAILED(hr)) cb->fail("could not queue frame " + std::to_string(index) + " (" + hr_text(hr) + ")");
    };

    std::string failure;
    while (next_write < end) {
        while (next_submit < end && next_submit < next_write + depth) submit(next_submit++);

        std::vector<uint8_t> pixels;
        {
            std::unique_lock<std::mutex> lock(cb->mu);
            cb->cv.wait(lock, [&] { return !cb->error.empty() || cb->ready.count(next_write); });
            if (!cb->error.empty()) { failure = cb->error; break; }
            pixels = std::move(cb->ready[next_write]);
            cb->ready.erase(next_write);
            if (!header_written) {
                const std::string header = "{\"width\":" + std::to_string(cb->out_width) +
                    ",\"height\":" + std::to_string(cb->out_height) +
                    ",\"pix_fmt\":\"rgb48le\",\"pipeline\":" + json_escape(s.pipeline_name) +
                    ",\"frames\":" + std::to_string(end - o.first) + "}\n";
                write_all(header.data(), header.size());
                header_written = true;
            }
        }
        write_all(pixels.data(), pixels.size());
        ++next_write;
    }
    s.codec->FlushJobs();
    std::fflush(stdout);
    if (!failure.empty()) die(4, failure);
    if (!header_written) {
        // A clip with zero frames still gets a header so the reader is never left waiting.
        const std::string header = "{\"width\":0,\"height\":0,\"pix_fmt\":\"rgb48le\",\"pipeline\":" +
                                   json_escape(s.pipeline_name) + ",\"frames\":0}\n";
        write_all(header.data(), header.size());
        std::fflush(stdout);
    }
    std::fprintf(stderr, "braw-bridge: decoded %llu frame(s) on %s\n",
                 static_cast<unsigned long long>(next_write - o.first), s.pipeline_name.c_str());
    return 0;
}

int cmd_audio(const Options& o) {
    set_binary_stdout();
    Session s;
    s.open(o.clip, "cpu", false);
    Ptr<IBlackmagicRawClipAudio> audio;
    if (FAILED(s.clip->QueryInterface(IID_IBlackmagicRawClipAudio, audio.out_void())) || !audio)
        die(3, "this clip has no audio");
    uint32_t bits = 0, channels = 0, rate = 0;
    uint64_t total = 0;
    if (FAILED(audio->GetAudioBitDepth(&bits)) || FAILED(audio->GetAudioChannelCount(&channels)) ||
        FAILED(audio->GetAudioSampleRate(&rate)) || FAILED(audio->GetAudioSampleCount(&total)) || channels == 0 || bits == 0)
        die(3, "could not read the clip's audio layout");

    const uint32_t chunk = 48000;
    const uint64_t frame_bytes = uint64_t(channels) * ((bits + 7) / 8);
    std::vector<uint8_t> buf(static_cast<size_t>(frame_bytes * chunk));
    uint64_t index = 0;
    while (index < total) {
        uint32_t samples_read = 0, bytes_read = 0;
        const HRESULT hr = audio->GetAudioSamples(static_cast<int64_t>(index), buf.data(), static_cast<uint32_t>(buf.size()),
                                                  chunk, &samples_read, &bytes_read);
        if (FAILED(hr)) die(4, "reading audio failed at sample " + std::to_string(index) + " (" + hr_text(hr) + ")");
        if (samples_read == 0) break;
        write_all(buf.data(), bytes_read);
        index += samples_read;
    }
    std::fflush(stdout);
    if (index < total)
        die(4, "audio ended early: got " + std::to_string(index) + " of " + std::to_string(total) + " samples");
    return 0;
}

} // namespace

int main(int argc, char** argv) {
    const Options o = parse_args(argc, argv);
    if (o.command == "version" || o.command == "--version") {
        std::printf("braw-bridge %s\n", BRAW_BRIDGE_VERSION);
        return 0;
    }
    if (o.command == "probe") return cmd_probe(o);
    if (o.command == "frames") return cmd_frames(o);
    return cmd_audio(o);
}
