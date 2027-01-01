#pragma once

// Does a card have an AV1 encoding block of its own?
//
// Intel's driver registers a "Hardware Accelerated AV1 Encoder MFT" on cards that have none (Iris Xe): the file
// calls itself "Hybrid AV1 Encoder", and its work runs on the processor. Measured 2026-12-29, 1282x752 at 30 fps:
// 2.6 cores for the app against 1 with H.264 on the same card and 0.8 with AV1 on an RTX 4060. By its name, its
// attributes and its speed it is a hardware encoder; Direct3D 12 tells the truth
// (docs/bugs/intel-hybrid-av1-was-taken-for-hardware.md).

#include <windows.h>

#include <d3d12.h>
#include <d3d12video.h>
#include <dxgi1_2.h>
#include <wrl/client.h>

#include <map>
#include <mutex>

namespace omni_media {

/// True only when the driver says so itself: it answers about encoding, encodes H.264 and not AV1. A system or a
/// driver that cannot answer leaves the encoder to its trial. With several cards of one vendor one that has the
/// block is enough, for Media Foundation's encoders are told apart by vendor here.
inline bool QueryVendorLacksAv1EncodeBlock(UINT vendor_id)
{
    // Not linked: the media library has to load where there is no Direct3D 12.
    const HMODULE library = ::LoadLibraryExW(L"d3d12.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (library == nullptr) {
        return false;
    }
    const auto create_device =
        reinterpret_cast<PFN_D3D12_CREATE_DEVICE>(::GetProcAddress(library, "D3D12CreateDevice"));
    Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
    if (create_device == nullptr || FAILED(::CreateDXGIFactory1(IID_PPV_ARGS(factory.GetAddressOf())))) {
        return false;
    }
    bool lacks = false;
    Microsoft::WRL::ComPtr<IDXGIAdapter1> adapter;
    for (UINT i = 0; factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf()) == S_OK; ++i) {
        DXGI_ADAPTER_DESC1 desc = {};
        if (FAILED(adapter->GetDesc1(&desc)) || desc.VendorId != vendor_id) {
            continue;
        }
        Microsoft::WRL::ComPtr<ID3D12Device> device;
        Microsoft::WRL::ComPtr<ID3D12VideoDevice> video;
        if (FAILED(create_device(adapter.Get(), D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(device.GetAddressOf()))) ||
            FAILED(device.As(&video))) {
            return false;
        }
        D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC h264 = {0, D3D12_VIDEO_ENCODER_CODEC_H264, FALSE};
        D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC av1 = {0, D3D12_VIDEO_ENCODER_CODEC_AV1, FALSE};
        if (FAILED(video->CheckFeatureSupport(D3D12_FEATURE_VIDEO_ENCODER_CODEC, &h264, sizeof(h264))) ||
            FAILED(video->CheckFeatureSupport(D3D12_FEATURE_VIDEO_ENCODER_CODEC, &av1, sizeof(av1))) ||
            !h264.IsSupported || av1.IsSupported) {
            return false;
        }
        lacks = true;
    }
    return lacks;
}

/// The same, asked once per vendor: a card's blocks do not change while the process runs.
inline bool VendorLacksAv1EncodeBlock(UINT vendor_id)
{
    static std::mutex mutex;
    static std::map<UINT, bool> known;
    std::lock_guard<std::mutex> lock(mutex);
    const auto found = known.find(vendor_id);
    if (found != known.end()) {
        return found->second;
    }
    return known[vendor_id] = QueryVendorLacksAv1EncodeBlock(vendor_id);
}

}  // namespace omni_media
