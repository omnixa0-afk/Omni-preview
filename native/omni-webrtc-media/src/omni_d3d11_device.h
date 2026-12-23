#pragma once

// The video-capable D3D11 device of a receive session, made in one place and shared.
//
// CreateVideoD3D11Device is the device creation that D3D11VideoRenderer::Initialize used to carry
// inline (same adapter chain, same flags, same multithread protection); the renderer now calls it,
// and so does OmniD3D11Device. OmniD3D11Device is the holder both the hardware decoder and the
// presenter use under webrtc::Call (docs/decisions/webrtc-call-migration.md, stage 1).

#if defined(_WIN32)

#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>

#include <d3d11.h>
#include <dxgi.h>
#include <wrl/client.h>

namespace omni_media {

/// Task #85 + #87 adapter choice. Fallback chain:
///   0) the user's explicitly chosen adapter (preferred_vendor_id, 0 = Auto),
///   1) Auto = the INTEGRATED GPU's media engine (Intel 0x8086) — the iGPU draws far less power than
///      waking the discrete GPU (NVDEC/3D) for a 1:1 720p call,
///   2) default HW adapter with video support, 3) default HW (no video → no hardware decode), 4) WARP.
/// Vendor-neutral: only the *adapter* is biased; the codec stays MF/DXVA on whatever it exposes.
/// The device is multithread-protected: the decoder MFT works on its own threads, and the decode
/// queue and the shell thread both use the immediate context.
inline HRESULT CreateVideoD3D11Device(
    UINT preferred_vendor_id,
    Microsoft::WRL::ComPtr<ID3D11Device>& device,
    Microsoft::WRL::ComPtr<ID3D11DeviceContext>& context)
{
    device.Reset();
    context.Reset();
    D3D_FEATURE_LEVEL feature_level = D3D_FEATURE_LEVEL_11_0;
    const UINT video_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    // Task #85: the first non-software DXGI adapter with the given PCI vendor id (0x8086 = Intel).
    // D3D_DRIVER_TYPE_UNKNOWN is mandatory when an explicit adapter is supplied. A failure HRESULT
    // when no such adapter exists lets the caller fall back to the default adapter / WARP.
    const auto create_on_vendor_adapter = [&](UINT vendor_id) -> HRESULT {
        Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
        if (FAILED(::CreateDXGIFactory1(IID_PPV_ARGS(factory.GetAddressOf())))) {
            return E_FAIL;
        }
        Microsoft::WRL::ComPtr<IDXGIAdapter1> adapter;
        for (UINT i = 0;
             factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf()) != DXGI_ERROR_NOT_FOUND;
             ++i) {
            DXGI_ADAPTER_DESC1 desc = {};
            if (FAILED(adapter->GetDesc1(&desc))) {
                continue;
            }
            if ((desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0 || desc.VendorId != vendor_id) {
                continue;
            }
            return ::D3D11CreateDevice(
                adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr, video_flags, nullptr, 0,
                D3D11_SDK_VERSION, device.GetAddressOf(), &feature_level, context.GetAddressOf());
        }
        return E_FAIL;
    };

    HRESULT hr = E_FAIL;
    if (preferred_vendor_id != 0) {
        hr = create_on_vendor_adapter(preferred_vendor_id);
    }
    if (FAILED(hr)) {
        hr = create_on_vendor_adapter(0x8086u);
    }
    if (FAILED(hr)) {
        hr = ::D3D11CreateDevice(
            nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, video_flags, nullptr, 0,
            D3D11_SDK_VERSION, device.GetAddressOf(), &feature_level, context.GetAddressOf());
    }
    if (FAILED(hr)) {
        hr = ::D3D11CreateDevice(
            nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0,
            D3D11_SDK_VERSION, device.GetAddressOf(), &feature_level, context.GetAddressOf());
    }
    if (FAILED(hr)) {
        hr = ::D3D11CreateDevice(
            nullptr, D3D_DRIVER_TYPE_WARP, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0,
            D3D11_SDK_VERSION, device.GetAddressOf(), &feature_level, context.GetAddressOf());
    }
    if (SUCCEEDED(hr) && device) {
        Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
        if (SUCCEEDED(device.As(&multithread)) && multithread) {
            multithread->SetMultithreadProtected(TRUE);
        }
    }
    return hr;
}

/// ONE DEVICE FOR THE DECODER AND THE PRESENTER, NOT TWO WITH SHARED HANDLES.
///
/// The decoder's output goes to the screen through a texture. On one device that is a GPU copy into
/// a pool slot and a draw from the same slot: the immediate context orders the two by submission,
/// so nothing else synchronises them. Two devices would need the slot made shareable
/// (D3D11_RESOURCE_MISC_SHARED_NTHANDLE + a keyed mutex, or a shared fence), opened on the other
/// device, and acquired and released around every copy and every draw — a second device's worth of
/// driver memory and a cross-device sync point on each frame, on the iGPU the receive path is
/// steered to for power. What one device costs instead is that the decode queue and the shell
/// thread share the immediate context. That is safe because the device is created
/// multithread-protected (each context call is serialised by D3D) and only the shell thread ever
/// sets pipeline state: the decode queue only issues CopySubresourceRegion, which touches none.
/// The legacy path already ran the decoder MFT's threads and the shell thread on this one device.
///
/// A removed device stays removed. Whoever sees it asks Replace(generation it saw): the first
/// caller makes the new device, a second one finds the generation already moved on. Holders of the
/// old device (textures in flight, the presenter) notice by generation().
class OmniD3D11Device {
public:
    /// nullptr when not even WARP could be created.
    static std::shared_ptr<OmniD3D11Device> Create(UINT preferred_vendor_id)
    {
        std::shared_ptr<OmniD3D11Device> holder(new OmniD3D11Device(preferred_vendor_id));
        if (!holder->device_) {
            return nullptr;
        }
        return holder;
    }

    Microsoft::WRL::ComPtr<ID3D11Device> device() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return device_;
    }

    uint64_t generation() const { return generation_.load(std::memory_order_acquire); }

    /// The device and the generation it has, read together (a Replace between two separate reads
    /// would pair a new device with the old generation).
    struct Current {
        Microsoft::WRL::ComPtr<ID3D11Device> device;
        uint64_t generation = 0;
    };
    Current current() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return {device_, generation_.load(std::memory_order_acquire)};
    }

    /// The device was removed (GPU hang or reset, driver update), or a stand said so.
    bool Lost() const
    {
        if (injected_loss_.load(std::memory_order_acquire)) {
            return true;
        }
        const Current now = current();
        return !now.device || FAILED(now.device->GetDeviceRemovedReason());
    }

    /// `lost_generation` is the generation the caller saw dead. True when a healthy device of a
    /// newer generation is in place afterwards (made here, or by another caller first). One loss is
    /// one replacement: the generation moves once, whichever thread asks, and later askers with the
    /// same generation find it already moved.
    ///
    /// The new device is made outside the lock (it takes hundreds of milliseconds); readers of the
    /// current device are not held up meanwhile. One maker at a time: a second caller for the same
    /// generation waits for the first and then finds the generation moved.
    bool Replace(uint64_t lost_generation)
    {
        std::lock_guard<std::mutex> making(replace_mutex_);
        if (generation_.load(std::memory_order_acquire) != lost_generation) {
            return true;
        }
        Microsoft::WRL::ComPtr<ID3D11Device> fresh;
        Microsoft::WRL::ComPtr<ID3D11DeviceContext> fresh_context;
        if (FAILED(CreateVideoD3D11Device(preferred_vendor_id_, fresh, fresh_context)) || !fresh) {
            return false;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        // Real = the old device itself reports removal, whatever a stand declared on top of it.
        if (!device_ || FAILED(device_->GetDeviceRemovedReason())) {
            real_losses_.fetch_add(1, std::memory_order_relaxed);
        }
        injected_loss_.store(false, std::memory_order_release);
        device_ = std::move(fresh);
        generation_.fetch_add(1, std::memory_order_acq_rel);
        return true;
    }

    /// Devices replaced because the driver removed them (DXGI_ERROR_DEVICE_HUNG and the like), as
    /// against the ones a stand declared lost. A fresh Intel device can hang on its first decode
    /// (docs/bugs/h264-first-decode-hung-the-intel-device.md); a stand that counts losses has to
    /// tell its own from these.
    uint64_t real_losses() const { return real_losses_.load(std::memory_order_relaxed); }

    /// STANDS ONLY — never called by the product, like the test_hw_* session keys. D3D11 has no call
    /// that removes a device (D3D12 has RemoveDevice, D3D11 does not), and a real TDR hangs the
    /// machine's display for seconds. This makes Lost() report true until the next Replace, so the
    /// recovery path — new device, new MFT, replay, new pool, the presenter switching over — runs
    /// end to end; the old device is in fact still healthy.
    void InjectLossForStandOnly() { injected_loss_.store(true, std::memory_order_release); }

private:
    explicit OmniD3D11Device(UINT preferred_vendor_id) : preferred_vendor_id_(preferred_vendor_id)
    {
        Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
        (void)CreateVideoD3D11Device(preferred_vendor_id_, device_, context);
    }

    const UINT preferred_vendor_id_;
    std::mutex replace_mutex_;  // taken before mutex_, only by Replace
    mutable std::mutex mutex_;
    Microsoft::WRL::ComPtr<ID3D11Device> device_;
    std::atomic<uint64_t> generation_{1};
    std::atomic<bool> injected_loss_{false};
    std::atomic<uint64_t> real_losses_{0};
};

}  // namespace omni_media

#endif  // _WIN32
