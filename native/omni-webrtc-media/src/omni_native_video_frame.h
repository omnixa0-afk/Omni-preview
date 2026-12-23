#pragma once

// A decoded picture that stays a D3D11 texture from the hardware decoder to the swapchain, as a
// webrtc::VideoFrame (docs/decisions/webrtc-call-migration.md, stage 1, risk "no copy to the CPU").
//
//   OmniTexturePool              a few NV12 textures of the decode size, handed out one per frame
//   OmniNativeVideoFrameBuffer   kNative VideoFrameBuffer over one slot; gives the slot back when the
//                                last frame holding it is gone. ToI420() is the readback path (no
//                                swapchain attached, tests) and is counted.
//   OmniVideoFrameSink           what Config::renderer of a VideoReceiveStream will be: OnFrame on the
//                                decode queue queues the frame, the shell tick presents the one
//                                Chrome's low-latency picker selects (omni_low_latency_renderer.h).

#if defined(_WIN32)

#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <vector>

#include <d3d11.h>
#include <wrl/client.h>

#include "api/scoped_refptr.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video/video_frame_buffer.h"
#include "api/video/video_sink_interface.h"
#include "system_wrappers/include/clock.h"
#include "d3d11_video_renderer.h"
#include "libyuv/convert.h"
#include "omni_d3d11_device.h"
#include "omni_video_frame_sink.h"

namespace omni_media {

/// Slots in a pool. The decode→present pipeline holds a frame in three places at once — the one the
/// decoder is copying into or delivering (decode queue), the newest one kept by the sink, and the
/// one the shell tick is drawing — and one slot more so that a frame the sink just replaced is not
/// the only thing standing between the decoder and an empty pool. Frames held longer (a stats
/// consumer, a recorder) eat into that one; when the pool is empty the decoder drops the frame and
/// counts it rather than blocking the decode queue.
constexpr size_t kNativeFramePoolSize = 4;

/// Counters for one receive stream's pictures. Shared by pools (a device loss builds a new pool) and
/// buffers; read from any thread.
struct OmniNativeFrameStats {
    std::atomic<uint64_t> frames_made{0};
    std::atomic<uint64_t> native_readbacks{0};
    std::atomic<uint64_t> readback_failures{0};
    std::atomic<uint64_t> pool_exhausted_drops{0};
};

class OmniNativeVideoFrameBuffer;

class OmniTexturePool : public std::enable_shared_from_this<OmniTexturePool> {
public:
    /// nullptr when the textures cannot be made. `generation` is the OmniD3D11Device generation
    /// `device` belongs to.
    static std::shared_ptr<OmniTexturePool> Create(
        const Microsoft::WRL::ComPtr<ID3D11Device>& device,
        uint64_t generation,
        int width,
        int height,
        std::shared_ptr<OmniNativeFrameStats> stats)
    {
        if (!device || width <= 0 || height <= 0) {
            return nullptr;
        }
        std::shared_ptr<OmniTexturePool> pool(new OmniTexturePool(device, generation, width, height, std::move(stats)));
        // NV12 needs even sizes; the visible size is kept apart.
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = static_cast<UINT>((width + 1) & ~1);
        desc.Height = static_cast<UINT>((height + 1) & ~1);
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = DXGI_FORMAT_NV12;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        for (size_t i = 0; i < kNativeFramePoolSize; ++i) {
            auto slot = std::make_unique<Slot>();
            if (FAILED(device->CreateTexture2D(&desc, nullptr, slot->texture.GetAddressOf()))) {
                return nullptr;
            }
            pool->slots_.push_back(std::move(slot));
        }
        return pool;
    }

    int width() const { return width_; }
    int height() const { return height_; }
    uint64_t generation() const { return generation_; }

    /// A free slot, or nullopt when every slot is in use (counted as a drop). Decode queue.
    std::optional<size_t> TryAcquire()
    {
        std::lock_guard<std::mutex> lock(mutex_);
        for (size_t i = 0; i < slots_.size(); ++i) {
            if (!slots_[i]->busy) {
                slots_[i]->busy = true;
                return i;
            }
        }
        stats_->pool_exhausted_drops.fetch_add(1, std::memory_order_relaxed);
        return std::nullopt;
    }

    void Release(size_t slot)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        slots_[slot]->busy = false;
    }

    /// GPU copy of the visible part (left, top, and this pool's size from there) of a decoder output (a slice of its texture array, padded to the
    /// codec's block size) into the slot — what StoreHwNv12Frame does for the legacy render texture.
    /// The caller checked the device is alive. Decode queue.
    bool CopyInto(size_t slot, ID3D11Texture2D* source, UINT subresource, int left, int top)
    {
        D3D11_TEXTURE2D_DESC source_desc = {};
        source->GetDesc(&source_desc);
        D3D11_BOX box = {};
        box.left = static_cast<UINT>((std::min)((std::max)(left, 0), static_cast<int>(source_desc.Width) - 1));
        box.top = static_cast<UINT>((std::min)((std::max)(top, 0), static_cast<int>(source_desc.Height) - 1));
        box.right = (std::min)(box.left + static_cast<UINT>(width_), source_desc.Width);
        box.bottom = (std::min)(box.top + static_cast<UINT>(height_), source_desc.Height);
        box.back = 1;
        context_->CopySubresourceRegion(slots_[slot]->texture.Get(), 0, 0, 0, 0, source, subresource, &box);
        return true;
    }

    ID3D11Texture2D* texture(size_t slot) const { return slots_[slot]->texture.Get(); }

    /// The slot's picture as I420, through a staging texture. Any thread; one readback per slot at a
    /// time. nullptr when the device is gone or the copy failed.
    webrtc::scoped_refptr<webrtc::I420BufferInterface> ReadbackI420(size_t slot)
    {
        Slot& s = *slots_[slot];
        std::lock_guard<std::mutex> lock(s.staging_mutex);
        D3D11_TEXTURE2D_DESC desc = {};
        s.texture->GetDesc(&desc);
        if (!s.staging) {
            D3D11_TEXTURE2D_DESC staging_desc = desc;
            staging_desc.Usage = D3D11_USAGE_STAGING;
            staging_desc.BindFlags = 0;
            staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            staging_desc.MiscFlags = 0;
            if (FAILED(device_->CreateTexture2D(&staging_desc, nullptr, s.staging.GetAddressOf()))) {
                return nullptr;
            }
        }
        context_->CopySubresourceRegion(s.staging.Get(), 0, 0, 0, 0, s.texture.Get(), 0, nullptr);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        if (FAILED(context_->Map(s.staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) {
            return nullptr;
        }
        // Map waits for the GPU, so the device's fate is known here. A device that died meanwhile
        // still maps, and the bytes are zeros — an all-green picture, never to be handed on.
        if (FAILED(device_->GetDeviceRemovedReason())) {
            context_->Unmap(s.staging.Get(), 0);
            return nullptr;
        }
        const auto* y = static_cast<const uint8_t*>(mapped.pData);
        const uint8_t* uv = y + static_cast<size_t>(mapped.RowPitch) * desc.Height;
        webrtc::scoped_refptr<webrtc::I420Buffer> i420 = webrtc::I420Buffer::Create(width_, height_);
        libyuv::NV12ToI420(y, static_cast<int>(mapped.RowPitch), uv, static_cast<int>(mapped.RowPitch),
                           i420->MutableDataY(), i420->StrideY(), i420->MutableDataU(), i420->StrideU(),
                           i420->MutableDataV(), i420->StrideV(), width_, height_);
        context_->Unmap(s.staging.Get(), 0);
        return i420;
    }

    OmniNativeFrameStats& stats() const { return *stats_; }

private:
    struct Slot {
        Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
        Microsoft::WRL::ComPtr<ID3D11Texture2D> staging;  // made on the first readback of this slot
        std::mutex staging_mutex;
        bool busy = false;  // guarded by the pool's mutex
    };

    OmniTexturePool(
        const Microsoft::WRL::ComPtr<ID3D11Device>& device,
        uint64_t generation,
        int width,
        int height,
        std::shared_ptr<OmniNativeFrameStats> stats)
        : device_(device), generation_(generation), width_(width), height_(height), stats_(std::move(stats))
    {
        device_->GetImmediateContext(context_.GetAddressOf());
    }

    Microsoft::WRL::ComPtr<ID3D11Device> device_;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
    const uint64_t generation_;
    const int width_;
    const int height_;
    std::shared_ptr<OmniNativeFrameStats> stats_;
    mutable std::mutex mutex_;
    std::vector<std::unique_ptr<Slot>> slots_;
};

class OmniNativeVideoFrameBuffer : public webrtc::VideoFrameBuffer {
public:
    static constexpr const char* kStorage = "omni-d3d11-nv12-slot";

    /// `slot` was taken with TryAcquire; the buffer gives it back.
    OmniNativeVideoFrameBuffer(std::shared_ptr<OmniTexturePool> pool, size_t slot)
        : pool_(std::move(pool)), slot_(slot)
    {
        pool_->stats().frames_made.fetch_add(1, std::memory_order_relaxed);
    }

    Type type() const override { return Type::kNative; }
    int width() const override { return pool_->width(); }
    int height() const override { return pool_->height(); }
    std::string storage_representation() const override { return kStorage; }

    /// THE READBACK: a copy of the picture into CPU memory. Called when nothing is attached to show
    /// it (no swapchain) and by tests; every call is counted, because a swapchain-attached receive
    /// must make none.
    webrtc::scoped_refptr<webrtc::I420BufferInterface> ToI420() override
    {
        pool_->stats().native_readbacks.fetch_add(1, std::memory_order_relaxed);
        webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 = pool_->ReadbackI420(slot_);
        if (!i420) {
            pool_->stats().readback_failures.fetch_add(1, std::memory_order_relaxed);
        }
        return i420;
    }

    webrtc::scoped_refptr<webrtc::VideoFrameBuffer> GetMappedFrameBuffer(
        std::span<Type> types) override
    {
        for (const Type type : types) {
            if (type == Type::kI420) {
                return ToI420();
            }
        }
        return nullptr;
    }

    ID3D11Texture2D* texture() const { return pool_->texture(slot_); }
    uint64_t device_generation() const { return pool_->generation(); }

protected:
    ~OmniNativeVideoFrameBuffer() override { pool_->Release(slot_); }

private:
    const std::shared_ptr<OmniTexturePool> pool_;
    const size_t slot_;
};

class OmniVideoFrameSink final : public OmniVideoFrameQueue {
public:
    enum class PresentResult {
        kNothing,        // no new frame
        kPresented,
        kFailed,         // a frame was there and could not be drawn
        kNoSwapChain,    // the renderer has no swapchain (or could not take the new device yet); the frame waits
        kSwapChainLost,  // the renderer is on a new device and has no swapchain yet: the shell makes one
    };

    /// A waiting hardware frame holds a pool texture: one stays free for the decoder's next picture.
    /// `renderer` belongs to the shell thread: AdoptDevice and Present are called there, serialised
    /// with the attach, resize and detach calls the shell already makes.
    /// `clock`: the Call's, the one its receive stream stamps packet arrival with.
    OmniVideoFrameSink(std::shared_ptr<OmniD3D11Device> device, D3D11VideoRenderer* renderer, webrtc::Clock* clock,
                       std::shared_ptr<OmniPlayoutAge> age)
        : OmniVideoFrameQueue(clock, std::move(age), kNativeFramePoolSize - 1), device_(std::move(device)), renderer_(renderer)
    {
    }

    /// Put the renderer on the session's current device. Shell thread, before a swapchain is made.
    /// The generation is taken only when the renderer really is on that device: a failure is tried
    /// again on the next tick, never left as "adopted".
    bool AdoptDevice()
    {
        const OmniD3D11Device::Current current = device_->current();
        if (!renderer_->UseDevice(current.device.Get())) {
            return false;
        }
        renderer_generation_ = current.generation;
        return true;
    }

    /// Shell tick (not the UI thread). Draws the frame the picker selects for this tick, if any.
    PresentResult Present()
    {
        if (device_->generation() != renderer_generation_) {
            // The decoder replaced a dead device. Everything the renderer made is on the dead one;
            // the shell makes a new swapchain on the new device and binds it to the panel.
            if (!AdoptDevice()) {
                return PresentResult::kNoSwapChain;
            }
            swapchain_owed_ = true;
        }
        if (swapchain_owed_) {
            // Asked until the shell has made one: a swapchain that failed once is asked for again on
            // the next tick, not given up on.
            if (!renderer_->HasSwapChain()) {
                return PresentResult::kSwapChainLost;
            }
            swapchain_owed_ = false;
        }
        if (!renderer_->HasSwapChain()) {
            return PresentResult::kNoSwapChain;
        }
        const std::optional<webrtc::VideoFrame> frame = PickForTick();
        if (!frame.has_value()) {
            return PresentResult::kNothing;
        }
        const webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer = frame->video_frame_buffer();
        bool drawn = false;
        if (buffer->type() == webrtc::VideoFrameBuffer::Type::kNative &&
            buffer->storage_representation() == OmniNativeVideoFrameBuffer::kStorage) {
            const auto* native = static_cast<const OmniNativeVideoFrameBuffer*>(buffer.get());
            if (native->device_generation() != renderer_generation_) {
                stats_.stale_device_frames.fetch_add(1, std::memory_order_relaxed);
                return PresentResult::kNothing;
            }
            drawn = renderer_->RenderNv12TextureToSwapChain(
                native->texture(), 0, native->width(), native->height());
            if (drawn) {
                stats_.native_presented.fetch_add(1, std::memory_order_relaxed);
            }
        } else {
            const webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 = buffer->ToI420();
            drawn = i420 &&
                renderer_->RenderI420ToSwapChain(
                    i420->DataY(), i420->StrideY(), i420->DataU(), i420->StrideU(), i420->DataV(),
                    i420->StrideV(), i420->width(), i420->height());
            if (drawn) {
                stats_.i420_presented.fetch_add(1, std::memory_order_relaxed);
            }
        }
        if (!drawn) {
            stats_.render_failures.fetch_add(1, std::memory_order_relaxed);
            return PresentResult::kFailed;
        }
        stats_.presented.fetch_add(1, std::memory_order_relaxed);
        presented_width_ = buffer->width();
        presented_height_ = buffer->height();
        return PresentResult::kPresented;
    }

    /// The size of the frame Present drew last (0 before the first). Shell thread, like Present.
    int presented_width() const { return presented_width_; }
    int presented_height() const { return presented_height_; }

private:
    const std::shared_ptr<OmniD3D11Device> device_;
    D3D11VideoRenderer* const renderer_;
    uint64_t renderer_generation_ = 0;  // shell thread
    bool swapchain_owed_ = false;       // shell thread: on a new device, no swapchain made on it yet
    int presented_width_ = 0;           // shell thread
    int presented_height_ = 0;          // shell thread
};

}  // namespace omni_media

#endif  // _WIN32
