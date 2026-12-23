#pragma once

// NVIDIA's encoder through the NVENC API, not through its Media Foundation MFT
// (docs/decisions/nvenc-direct.md). On a hybrid laptop in integrated-graphics mode the NVIDIA MFTs do
// not start in a process the driver has not routed to the NVIDIA card; NVENC opens a session on a
// D3D11 device made on that card and wakes it for the call only.
//
// One session encodes one stream: NV12 from system memory in, one coded frame out per call
// (synchronous, no B-frames, no lookahead — nothing is held back). Not thread-safe: the owner calls it
// from one thread (the encoder queue).

#if defined(_WIN32)

#include <windows.h>
#include <d3d11.h>
#include <d3d11_4.h>
#include <dxgi.h>
#include <wrl/client.h>

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#include "nvEncodeAPI.h"

namespace omni_media {

enum class NvencCodec { H264, Hevc, Av1 };

inline const char* NvencCodecLabel(NvencCodec codec)
{
    switch (codec) {
    case NvencCodec::H264:
        return "H.264";
    case NvencCodec::Hevc:
        return "HEVC";
    case NvencCodec::Av1:
        return "AV1";
    }
    return "?";
}

/// The name the probe remembers as the verified encoder; VendorIdFromFriendlyName reads it as NVIDIA.
inline std::string NvencEncoderName(NvencCodec codec)
{
    return std::string("NVIDIA NVENC ") + NvencCodecLabel(codec);
}

inline bool IsNvencEncoderName(const std::string& name)
{
    return name.rfind("NVIDIA NVENC ", 0) == 0;
}

/// An NVENC parameter struct, zeroed, with its version set (the API checks it).
template <typename T>
T NvencStruct(uint32_t version)
{
    T value{};
    value.version = version;
    return value;
}

/// THE NVIDIA DEVICE IS SHARED, AND WOKEN BEFORE IT IS NEEDED (2026-12-08).
///
/// Making a D3D11 device on a sleeping hybrid-laptop NVIDIA card powers the card up: ~3.5 s cold
/// (measured after a minute idle), ~0.4 s warm; the NVENC session on it then takes ~20 ms. Done in
/// InitEncode, that wait sat on the encode queue at the start of every call. So one device serves
/// every session of the process, and WarmUp makes it in the background ahead of the call and keeps it
/// for a while. Nothing holds it when no session and no warm-up do: the card can sleep between calls.
class NvencDevice {
public:
    /// The shared device, made now if nobody holds one (waits for a warm-up already making it).
    static std::shared_ptr<ID3D11Device> Acquire(std::string& error)
    {
        Slot& slot = TheSlot();
        std::unique_lock<std::mutex> lock(slot.mutex);
        slot.changed.wait(lock, [&] { return !slot.creating; });
        if (std::shared_ptr<ID3D11Device> live = slot.live.lock()) {
            return live;
        }
        slot.creating = true;
        lock.unlock();
        std::string made_error;
        std::shared_ptr<ID3D11Device> made = Make(made_error);
        lock.lock();
        slot.creating = false;
        slot.live = made;
        slot.last_error = made_error;
        slot.changed.notify_all();
        if (!made) {
            error = made_error;
        }
        return made;
    }

    /// Make the device in the background if nobody holds one, and hold it for `hold` (extended by
    /// a later call). For when a call is coming: by the time its encoder starts, the card is awake.
    static void WarmUp(std::chrono::milliseconds hold)
    {
        Slot& slot = TheSlot();
        {
            std::lock_guard<std::mutex> lock(slot.mutex);
            slot.hold_until = std::max(slot.hold_until, std::chrono::steady_clock::now() + hold);
            if (slot.holder_running) {
                slot.changed.notify_all();
                return;
            }
            slot.holder_running = true;
        }
        // Detached on purpose: it ends by itself when the hold runs out, and the slot it uses is
        // never destroyed (TheSlot), so process exit cannot pull state from under it.
        std::thread([&slot] {
            std::string error;
            std::shared_ptr<ID3D11Device> held = Acquire(error);
            std::unique_lock<std::mutex> lock(slot.mutex);
            while (std::chrono::steady_clock::now() < slot.hold_until) {
                const auto until = slot.hold_until;
                slot.changed.wait_until(lock, until);
            }
            slot.holder_running = false;
            lock.unlock();
            held.reset();
        }).detach();
    }

private:
    struct Slot {
        std::mutex mutex;
        std::condition_variable changed;
        std::weak_ptr<ID3D11Device> live;
        bool creating = false;
        bool holder_running = false;
        std::chrono::steady_clock::time_point hold_until{};
        std::string last_error;
    };

    static Slot& TheSlot()
    {
        // Never destroyed: a warm-up thread may still wait on it while the process exits.
        static Slot* const slot = new Slot();
        return *slot;
    }

    /// A D3D11 device on the first NVIDIA adapter, multithread-protected (sessions on several
    /// encode queues share it). Making it wakes the card.
    static std::shared_ptr<ID3D11Device> Make(std::string& error)
    {
        Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
        if (FAILED(::CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) {
            error = "CreateDXGIFactory1 failed";
            return nullptr;
        }
        Microsoft::WRL::ComPtr<IDXGIAdapter1> adapter;
        for (UINT index = 0; factory->EnumAdapters1(index, adapter.ReleaseAndGetAddressOf()) != DXGI_ERROR_NOT_FOUND;
             ++index) {
            DXGI_ADAPTER_DESC1 desc{};
            if (FAILED(adapter->GetDesc1(&desc)) || desc.VendorId != 0x10DE) {
                continue;
            }
            ID3D11Device* device = nullptr;
            const HRESULT hr = ::D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0, nullptr, 0,
                                                   D3D11_SDK_VERSION, &device, nullptr, nullptr);
            if (FAILED(hr) || device == nullptr) {
                error = "D3D11 device on the NVIDIA adapter failed: " + std::to_string(static_cast<long>(hr));
                return nullptr;
            }
            Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
            if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(&multithread))) && multithread) {
                multithread->SetMultithreadProtected(TRUE);
            }
            return std::shared_ptr<ID3D11Device>(device, [](ID3D11Device* d) { d->Release(); });
        }
        error = "no NVIDIA adapter";
        return nullptr;
    }
};

struct NvencFrame {
    std::vector<uint8_t> data;
    bool keyframe = false;
    int average_qp = -1;
};

class NvencSession {
public:
    /// A session of `codec` at width x height, or null with the reason in `error`.
    static std::unique_ptr<NvencSession> Create(
        NvencCodec codec, int width, int height, int fps, int bitrate_bps, std::string& error)
    {
        const Api* api = LoadApi(error);
        if (api == nullptr) {
            return nullptr;
        }
        std::unique_ptr<NvencSession> session(new NvencSession(*api, codec));
        if (!session->Open(width, height, fps, bitrate_bps, error)) {
            return nullptr;
        }
        return session;
    }

    /// Does this machine's NVIDIA card encode `codec` through NVENC? Opens and closes a session; the
    /// answer is kept for the process (the card and driver do not change under a running process).
    static bool Supports(NvencCodec codec)
    {
        static std::once_flag once;
        static bool supported[3] = {false, false, false};
        std::call_once(once, [] {
            std::string& error = UnavailableReasonStorage();
            const Api* api = LoadApi(error);
            if (api == nullptr) {
                return;
            }
            NvencSession probe(*api, NvencCodec::H264);
            if (!probe.OpenDevice(error) || !probe.OpenEncoder(error)) {
                return;
            }
            uint32_t count = 0;
            if (api->functions.nvEncGetEncodeGUIDCount(probe.encoder_, &count) != NV_ENC_SUCCESS || count == 0) {
                return;
            }
            std::vector<GUID> guids(count);
            uint32_t got = 0;
            if (api->functions.nvEncGetEncodeGUIDs(probe.encoder_, guids.data(), count, &got) != NV_ENC_SUCCESS) {
                return;
            }
            for (uint32_t i = 0; i < got && i < count; ++i) {
                for (const NvencCodec known : {NvencCodec::H264, NvencCodec::Hevc, NvencCodec::Av1}) {
                    if (std::memcmp(&guids[i], &CodecGuid(known), sizeof(GUID)) == 0) {
                        supported[static_cast<int>(known)] = true;
                    }
                }
            }
        });
        return supported[static_cast<int>(codec)];
    }

    /// Why NVENC is not used on this machine, once `Supports` has run; empty when it opened. The
    /// fallback to a Media Foundation encoder is silent otherwise, and that encoder cannot follow a
    /// live rate change (an old driver below the header's API once put a desktop on it unseen).
    static std::string UnavailableReason()
    {
        (void)Supports(NvencCodec::H264);
        return UnavailableReasonStorage();
    }

    ~NvencSession()
    {
        DestroyBuffers();
        if (encoder_ != nullptr) {
            api_.functions.nvEncDestroyEncoder(encoder_);
        }
    }

    NvencSession(const NvencSession&) = delete;
    NvencSession& operator=(const NvencSession&) = delete;

    const std::string& Name() const { return name_; }
    int Width() const { return width_; }
    int Height() const { return height_; }

    /// Encode one NV12 frame. The coded frame comes back in `out` (empty data only on an error).
    bool Encode(
        const uint8_t* y, int y_stride, const uint8_t* uv, int uv_stride, bool keyframe, uint64_t timestamp,
        NvencFrame& out, std::string& error)
    {
        out = NvencFrame{};
        NV_ENC_LOCK_INPUT_BUFFER lock_input = NvencStruct<NV_ENC_LOCK_INPUT_BUFFER>(NV_ENC_LOCK_INPUT_BUFFER_VER);
        lock_input.inputBuffer = input_;
        NVENCSTATUS status = api_.functions.nvEncLockInputBuffer(encoder_, &lock_input);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncLockInputBuffer", status);
            return false;
        }
        const uint32_t pitch = lock_input.pitch;
        auto* target = static_cast<uint8_t*>(lock_input.bufferDataPtr);
        for (int row = 0; row < height_; ++row) {
            std::memcpy(target + static_cast<size_t>(row) * pitch, y + static_cast<size_t>(row) * y_stride,
                        static_cast<size_t>(width_));
        }
        uint8_t* target_uv = target + static_cast<size_t>(pitch) * height_;
        for (int row = 0; row < height_ / 2; ++row) {
            std::memcpy(target_uv + static_cast<size_t>(row) * pitch, uv + static_cast<size_t>(row) * uv_stride,
                        static_cast<size_t>(width_));
        }
        api_.functions.nvEncUnlockInputBuffer(encoder_, input_);

        NV_ENC_PIC_PARAMS picture = NvencStruct<NV_ENC_PIC_PARAMS>(NV_ENC_PIC_PARAMS_VER);
        picture.inputWidth = static_cast<uint32_t>(width_);
        picture.inputHeight = static_cast<uint32_t>(height_);
        picture.inputPitch = pitch;
        picture.inputBuffer = input_;
        picture.outputBitstream = bitstream_;
        picture.bufferFmt = NV_ENC_BUFFER_FORMAT_NV12;
        picture.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        picture.inputTimeStamp = timestamp;
        if (keyframe || force_keyframe_) {
            picture.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        status = api_.functions.nvEncEncodePicture(encoder_, &picture);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncEncodePicture", status);
            return false;
        }
        force_keyframe_ = false;

        NV_ENC_LOCK_BITSTREAM lock_output = NvencStruct<NV_ENC_LOCK_BITSTREAM>(NV_ENC_LOCK_BITSTREAM_VER);
        lock_output.outputBitstream = bitstream_;
        status = api_.functions.nvEncLockBitstream(encoder_, &lock_output);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncLockBitstream", status);
            return false;
        }
        const auto* bytes = static_cast<const uint8_t*>(lock_output.bitstreamBufferPtr);
        out.data.assign(bytes, bytes + lock_output.bitstreamSizeInBytes);
        out.keyframe = lock_output.pictureType == NV_ENC_PIC_TYPE_IDR || lock_output.pictureType == NV_ENC_PIC_TYPE_I;
        out.average_qp = static_cast<int>(lock_output.frameAvgQP);
        api_.functions.nvEncUnlockBitstream(encoder_, bitstream_);
        if (out.data.empty()) {
            error = name_ + " gave an empty frame";
            return false;
        }
        return true;
    }

    /// New target rate and frame rate, in place (no key frame).
    bool SetRates(int bitrate_bps, int fps, std::string& error)
    {
        bitrate_bps = std::max(bitrate_bps, 10'000);
        fps = std::clamp(fps, 1, 120);
        if (bitrate_bps == bitrate_bps_ && fps == fps_) {
            return true;
        }
        bitrate_bps_ = bitrate_bps;
        fps_ = fps;
        ApplyRateConfig();
        return Reconfigure(/*reset=*/false, error);
    }

    /// New resolution in place when it fits the session's maximum, with a key frame. False: make a
    /// new session.
    bool Resize(int width, int height, std::string& error)
    {
        if (width == width_ && height == height_) {
            force_keyframe_ = true;
            return true;
        }
        if (width > static_cast<int>(init_.maxEncodeWidth) || height > static_cast<int>(init_.maxEncodeHeight)) {
            error = "beyond the session's maximum";
            return false;
        }
        const int old_width = width_;
        const int old_height = height_;
        width_ = width;
        height_ = height;
        SetPictureSize();
        if (!Reconfigure(/*reset=*/true, error)) {
            width_ = old_width;
            height_ = old_height;
            SetPictureSize();
            return false;
        }
        DestroyBuffers();
        return CreateBuffers(error);
    }

    void RequestKeyframe() { force_keyframe_ = true; }

private:
    static std::string& UnavailableReasonStorage()
    {
        static std::string reason;
        return reason;
    }

    struct Api {
        HMODULE library = nullptr;
        NV_ENCODE_API_FUNCTION_LIST functions = NvencStruct<NV_ENCODE_API_FUNCTION_LIST>(NV_ENCODE_API_FUNCTION_LIST_VER);
    };

    /// The library and its function table, once per process; null when the driver has none or is
    /// older than the header's API.
    static const Api* LoadApi(std::string& error)
    {
        static std::once_flag once;
        static Api api;
        static bool loaded = false;
        static std::string load_error;
        std::call_once(once, [] {
            api.library = ::LoadLibraryExW(L"nvEncodeAPI64.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
            if (api.library == nullptr) {
                load_error = "no nvEncodeAPI64.dll (no NVIDIA driver)";
                return;
            }
            using MaxVersion = NVENCSTATUS(NVENCAPI*)(uint32_t*);
            using CreateInstance = NVENCSTATUS(NVENCAPI*)(NV_ENCODE_API_FUNCTION_LIST*);
            auto max_version = reinterpret_cast<MaxVersion>(
                ::GetProcAddress(api.library, "NvEncodeAPIGetMaxSupportedVersion"));
            auto create = reinterpret_cast<CreateInstance>(::GetProcAddress(api.library, "NvEncodeAPICreateInstance"));
            uint32_t version = 0;
            if (max_version == nullptr || create == nullptr || max_version(&version) != NV_ENC_SUCCESS) {
                load_error = "nvEncodeAPI64.dll without the NVENC entry points";
                return;
            }
            // The driver reports major << 4 | minor.
            const uint32_t needed = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
            if (version < needed) {
                load_error = "NVIDIA driver NVENC API " + std::to_string(version >> 4) + "." +
                    std::to_string(version & 0xF) + " is older than " + std::to_string(NVENCAPI_MAJOR_VERSION) +
                    "." + std::to_string(NVENCAPI_MINOR_VERSION);
                return;
            }
            if (create(&api.functions) != NV_ENC_SUCCESS || api.functions.nvEncOpenEncodeSessionEx == nullptr) {
                load_error = "NvEncodeAPICreateInstance failed";
                return;
            }
            loaded = true;
        });
        if (!loaded) {
            error = load_error;
            return nullptr;
        }
        return &api;
    }

    static const GUID& CodecGuid(NvencCodec codec)
    {
        switch (codec) {
        case NvencCodec::Hevc:
            return NV_ENC_CODEC_HEVC_GUID;
        case NvencCodec::Av1:
            return NV_ENC_CODEC_AV1_GUID;
        case NvencCodec::H264:
        default:
            return NV_ENC_CODEC_H264_GUID;
        }
    }

    NvencSession(const Api& api, NvencCodec codec) : api_(api), codec_(codec), name_(NvencEncoderName(codec)) {}

    std::string Describe(const char* call, NVENCSTATUS status) const
    {
        std::string text = name_ + " " + call + " failed: " + std::to_string(static_cast<int>(status));
        if (encoder_ != nullptr && api_.functions.nvEncGetLastErrorString != nullptr) {
            if (const char* last = api_.functions.nvEncGetLastErrorString(encoder_); last != nullptr && last[0] != '\0') {
                text += std::string(" (") + last + ")";
            }
        }
        return text;
    }

    bool OpenDevice(std::string& error)
    {
        device_ = NvencDevice::Acquire(error);
        return device_ != nullptr;
    }

    bool OpenEncoder(std::string& error)
    {
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS params = NvencStruct<NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS>(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
        params.device = device_.get();
        params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        params.apiVersion = NVENCAPI_VERSION;
        const NVENCSTATUS status = api_.functions.nvEncOpenEncodeSessionEx(&params, &encoder_);
        if (status != NV_ENC_SUCCESS) {
            encoder_ = nullptr;
            error = Describe("nvEncOpenEncodeSessionEx", status);
            return false;
        }
        return true;
    }

    bool Open(int width, int height, int fps, int bitrate_bps, std::string& error)
    {
        if (!Supports(codec_)) {
            error = name_ + ": the NVIDIA card does not encode this codec";
            return false;
        }
        if (!OpenDevice(error) || !OpenEncoder(error)) {
            return false;
        }
        width_ = width;
        height_ = height;
        fps_ = std::clamp(fps, 1, 120);
        bitrate_bps_ = std::max(bitrate_bps, 10'000);

        NV_ENC_PRESET_CONFIG preset = NvencStruct<NV_ENC_PRESET_CONFIG>(NV_ENC_PRESET_CONFIG_VER);
        preset.presetCfg.version = NV_ENC_CONFIG_VER;
        NVENCSTATUS status = api_.functions.nvEncGetEncodePresetConfigEx(
            encoder_, CodecGuid(codec_), NV_ENC_PRESET_P4_GUID, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, &preset);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncGetEncodePresetConfigEx", status);
            return false;
        }
        config_ = preset.presetCfg;
        config_.version = NV_ENC_CONFIG_VER;
        // A real-time call: every frame references the one before, no B-frames, key frames only on
        // request (a lost one is asked for by PLI).
        config_.gopLength = NVENC_INFINITE_GOPLENGTH;
        config_.frameIntervalP = 1;
        config_.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        config_.rcParams.enableLookahead = 0;
        switch (codec_) {
        case NvencCodec::H264:
            // The line the session announces is Constrained Baseline (profile-level-id 42001f).
            config_.profileGUID = NV_ENC_H264_PROFILE_BASELINE_GUID;
            config_.encodeCodecConfig.h264Config.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            config_.encodeCodecConfig.h264Config.repeatSPSPPS = 1;
            break;
        case NvencCodec::Hevc:
            config_.profileGUID = NV_ENC_HEVC_PROFILE_MAIN_GUID;
            config_.encodeCodecConfig.hevcConfig.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            config_.encodeCodecConfig.hevcConfig.repeatSPSPPS = 1;
            break;
        case NvencCodec::Av1:
            config_.profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID;
            config_.encodeCodecConfig.av1Config.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            config_.encodeCodecConfig.av1Config.repeatSeqHdr = 1;
            // Low-overhead OBUs with sizes: what the RTP packetizer takes.
            config_.encodeCodecConfig.av1Config.outputAnnexBFormat = 0;
            break;
        }
        ApplyRateConfig();

        init_ = NvencStruct<NV_ENC_INITIALIZE_PARAMS>(NV_ENC_INITIALIZE_PARAMS_VER);
        init_.encodeGUID = CodecGuid(codec_);
        init_.presetGUID = NV_ENC_PRESET_P4_GUID;
        init_.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        init_.enablePTD = 1;
        init_.enableEncodeAsync = 0;
        init_.encodeConfig = &config_;
        // Room to grow in place: the call's quality steps move within this without a new session.
        init_.maxEncodeWidth = static_cast<uint32_t>(std::max(width, 1920));
        init_.maxEncodeHeight = static_cast<uint32_t>(std::max(height, 1088));
        SetPictureSize();
        status = api_.functions.nvEncInitializeEncoder(encoder_, &init_);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncInitializeEncoder", status);
            return false;
        }
        return CreateBuffers(error);
    }

    void SetPictureSize()
    {
        init_.encodeWidth = static_cast<uint32_t>(width_);
        init_.encodeHeight = static_cast<uint32_t>(height_);
        init_.darWidth = static_cast<uint32_t>(width_);
        init_.darHeight = static_cast<uint32_t>(height_);
        init_.frameRateNum = static_cast<uint32_t>(fps_);
        init_.frameRateDen = 1;
    }

    /// CBR at the target, with a buffer of two frames: a frame (a key frame too) takes about two
    /// frame intervals of the link, never the hundreds of milliseconds an unbounded one would hold the
    /// pacer for — and the receiver sizes its jitter buffer by the largest frame, so the buffer is
    /// delay at the far end too. For the screen as well (live pair 2026-12-10): a one-second buffer
    /// (upstream's screenshare rate control) made 150-190 KB frames and 118 ms of receiver buffer; two
    /// frames gave 90 ms end to end at 30 fps and 30 ms at 60. The "blinks" that had argued for the big
    /// buffer were spurious key frames (CallVideoService.Control.cs, RequestKeyframe), not this.
    void ApplyRateConfig()
    {
        config_.rcParams.averageBitRate = static_cast<uint32_t>(bitrate_bps_);
        config_.rcParams.maxBitRate = static_cast<uint32_t>(bitrate_bps_);
        const uint32_t frame_bits = static_cast<uint32_t>(bitrate_bps_ / std::max(fps_, 1));
        config_.rcParams.vbvBufferSize = frame_bits * 2;
        config_.rcParams.vbvInitialDelay = frame_bits * 2;
        init_.frameRateNum = static_cast<uint32_t>(fps_);
        init_.frameRateDen = 1;
    }

    bool Reconfigure(bool reset, std::string& error)
    {
        NV_ENC_RECONFIGURE_PARAMS params = NvencStruct<NV_ENC_RECONFIGURE_PARAMS>(NV_ENC_RECONFIGURE_PARAMS_VER);
        params.reInitEncodeParams = init_;
        params.reInitEncodeParams.encodeConfig = &config_;
        params.resetEncoder = reset ? 1 : 0;
        params.forceIDR = reset ? 1 : 0;
        const NVENCSTATUS status = api_.functions.nvEncReconfigureEncoder(encoder_, &params);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncReconfigureEncoder", status);
            return false;
        }
        return true;
    }

    bool CreateBuffers(std::string& error)
    {
        NV_ENC_CREATE_INPUT_BUFFER input = NvencStruct<NV_ENC_CREATE_INPUT_BUFFER>(NV_ENC_CREATE_INPUT_BUFFER_VER);
        input.width = static_cast<uint32_t>(width_);
        input.height = static_cast<uint32_t>(height_);
        input.bufferFmt = NV_ENC_BUFFER_FORMAT_NV12;
        NVENCSTATUS status = api_.functions.nvEncCreateInputBuffer(encoder_, &input);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncCreateInputBuffer", status);
            return false;
        }
        input_ = input.inputBuffer;
        NV_ENC_CREATE_BITSTREAM_BUFFER output = NvencStruct<NV_ENC_CREATE_BITSTREAM_BUFFER>(NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        status = api_.functions.nvEncCreateBitstreamBuffer(encoder_, &output);
        if (status != NV_ENC_SUCCESS) {
            error = Describe("nvEncCreateBitstreamBuffer", status);
            return false;
        }
        bitstream_ = output.bitstreamBuffer;
        return true;
    }

    void DestroyBuffers()
    {
        if (encoder_ == nullptr) {
            return;
        }
        if (input_ != nullptr) {
            api_.functions.nvEncDestroyInputBuffer(encoder_, input_);
            input_ = nullptr;
        }
        if (bitstream_ != nullptr) {
            api_.functions.nvEncDestroyBitstreamBuffer(encoder_, bitstream_);
            bitstream_ = nullptr;
        }
    }

    const Api& api_;
    const NvencCodec codec_;
    const std::string name_;
    std::shared_ptr<ID3D11Device> device_;
    void* encoder_ = nullptr;
    NV_ENC_INITIALIZE_PARAMS init_ = NvencStruct<NV_ENC_INITIALIZE_PARAMS>(NV_ENC_INITIALIZE_PARAMS_VER);
    NV_ENC_CONFIG config_ = NvencStruct<NV_ENC_CONFIG>(NV_ENC_CONFIG_VER);
    NV_ENC_INPUT_PTR input_ = nullptr;
    NV_ENC_OUTPUT_PTR bitstream_ = nullptr;
    int width_ = 0;
    int height_ = 0;
    int fps_ = 30;
    int bitrate_bps_ = 0;
    bool force_keyframe_ = false;
};

}  // namespace omni_media

#endif  // _WIN32
