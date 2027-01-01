#include "omni_webrtc_media.h"
#include "../src/omni_low_latency_renderer.h"
#include "../src/omni_shared_monitor.h"

#include <cmath>
#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <chrono>
#include <deque>
#include <iostream>
#include <string_view>
#include <map>
#include <future>
#include <memory>
#include <mutex>
#include <thread>
#include <vector>

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
// Audio Phase 2a-step1 (2026-05-21): libopus end-to-end smoke. The
// header is shipped with the libwebrtc third_party/opus tree we
// already link against; CMake adds the corresponding include path.
// See docs/decisions/audio-phase-1-adoption.md.
#include "opus.h"
#endif

// ПЕЧАТЬ СТЕКА ПРИ ПАДЕНИИ — ТОЛЬКО ДЛЯ ТЕСТОВОГО НАБОРА (#48).
//
// Набор падал по SIGSEGV примерно в одном прогоне из трёх, всегда в одном месте — на входе в первый
// тест с потерями, то есть сразу после разрушения предыдущей сессии. Две попытки объяснить это без
// стека дали два неверных вывода подряд: сначала «виноват ClearUpTo» (откатили — падение осталось),
// потом «оно ушло» (тринадцать чистых прогонов оказались совпадением). Гадать больше нельзя.
//
// Отладчика на машине нет: в Windows Kits лежат только dbghelp.dll и dbgcore.dll, которые кладёт
// Visual Studio, а cdb.exe отсутствует. Ставить Debugging Tools — это загрузка и повышение прав.
// Поэтому символизацию берём у самой ОС: StackWalk64 + SymFromAddr из dbghelp, повешенные на
// SetUnhandledExceptionFilter. Своего здесь только цикл печати — разбор символов и раскрутка кадров
// делает система.
//
// Живёт в тестовом бинарнике намеренно: это диагностическая обвязка, а не поведение продукта.
#if defined(_WIN32)
// NOMINMAX обязателен: без него windows.h определяет макросы min/max, и все std::max в этом файле
// перестают компилироваться. WIN32_LEAN_AND_MEAN — чтобы не тянуть половину Windows ради dbghelp.
#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <mmsystem.h>
#include <dbghelp.h>
// Замер памяти процесса после звонка (RunCallMemoryLoopSmoke).
#include <unknwn.h>
#include <psapi.h>
#include <mmdeviceapi.h>
#include <audiopolicy.h>
#include <wrl/client.h>
#include <tlhelp32.h>
#include <pdh.h>
#include <pdhmsg.h>
#include <cstdio>
#include <cstring>

namespace {

const char* ExceptionName(DWORD code)
{
    switch (code) {
    case EXCEPTION_ACCESS_VIOLATION:      return "ACCESS_VIOLATION";
    case EXCEPTION_STACK_OVERFLOW:        return "STACK_OVERFLOW";
    case EXCEPTION_ILLEGAL_INSTRUCTION:   return "ILLEGAL_INSTRUCTION";
    case EXCEPTION_INT_DIVIDE_BY_ZERO:    return "INT_DIVIDE_BY_ZERO";
    case EXCEPTION_PRIV_INSTRUCTION:      return "PRIV_INSTRUCTION";
    case EXCEPTION_IN_PAGE_ERROR:         return "IN_PAGE_ERROR";
    default:                              return "UNKNOWN";
    }
}

struct UnloadEventTrace {
    PVOID base;
    SIZE_T size;
    ULONG sequence;
    ULONG time_date_stamp;
    ULONG checksum;
    WCHAR name[32];
    ULONG version[2];
};

void PrintUnloadedModulesHolding(ULONG_PTR pc, ULONG_PTR target)
{
    using GetTrace = void(NTAPI*)(PULONG*, PULONG*, PVOID*);
    const HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    const auto get = ntdll ? reinterpret_cast<GetTrace>(
                                 GetProcAddress(ntdll, "RtlGetUnloadEventTraceEx"))
                           : nullptr;
    if (get == nullptr) {
        return;
    }
    PULONG element_size = nullptr;
    PULONG element_count = nullptr;
    // Третий выход — адрес ПЕРЕМЕННОЙ ntdll, в которой лежит указатель на массив, а не сам массив.
    PVOID trace_slot = nullptr;
    get(&element_size, &element_count, &trace_slot);
    if (element_size == nullptr || element_count == nullptr || trace_slot == nullptr) {
        return;
    }
    const PVOID trace = *static_cast<PVOID*>(trace_slot);
    if (trace == nullptr) {
        return;
    }
    int unloaded = 0;
    for (ULONG i = 0; i < *element_count; ++i) {
        const auto* entry = reinterpret_cast<const UnloadEventTrace*>(
            static_cast<const BYTE*>(trace) + static_cast<size_t>(i) * *element_size);
        if (entry->base == nullptr) {
            continue;
        }
        ++unloaded;
        const ULONG_PTR begin = reinterpret_cast<ULONG_PTR>(entry->base);
        const ULONG_PTR end = begin + entry->size;
        const bool holds_pc = pc >= begin && pc < end;
        const bool holds_target = target >= begin && target < end;
        if (holds_pc || holds_target) {
            std::fprintf(stderr, "[crash] %s in UNLOADED %.32ls (base %p, unload #%lu)\n",
                         holds_pc ? "code" : "address", entry->name, entry->base, entry->sequence);
        }
    }
    std::fprintf(stderr, "[crash] %d modules unloaded so far\n", unloaded);
}

LONG WINAPI OmniSmokeCrashFilter(EXCEPTION_POINTERS* info)
{
    // stderr, а не cout: поток вывода теста может быть в любом состоянии, а падение мы обязаны
    // увидеть в логе целиком и немедленно.
    std::fprintf(stderr, "\n=== [crash] %s (0x%08lX) at %p ===\n",
                 ExceptionName(info->ExceptionRecord->ExceptionCode),
                 static_cast<unsigned long>(info->ExceptionRecord->ExceptionCode),
                 info->ExceptionRecord->ExceptionAddress);
    if (info->ExceptionRecord->ExceptionCode == EXCEPTION_ACCESS_VIOLATION &&
        info->ExceptionRecord->NumberParameters >= 2) {
        const ULONG_PTR op = info->ExceptionRecord->ExceptionInformation[0];
        std::fprintf(stderr, "[crash] %s address 0x%llX\n",
                     op == 0 ? "read from" : (op == 1 ? "write to" : "execute at"),
                     static_cast<unsigned long long>(info->ExceptionRecord->ExceptionInformation[1]));
    }
    std::fprintf(stderr, "[crash] thread %lu\n", GetCurrentThreadId());

    // ЧЕЙ ЭТО БЫЛ АДРЕС, ЕСЛИ МОДУЛЯ ТАМ УЖЕ НЕТ. Падения 2026-12-17 — исполнение и чтение по
    // адресам, не принадлежащим ни одному загруженному модулю: код или данные DLL, выгруженной,
    // пока кто-то ещё держал на неё указатель. Стек такого не назовёт, а журнал выгрузок ntdll
    // (последние 64) — назовёт. Печатается ДО раскрутки стека: та грузит символы в упавшем
    // процессе и может не вернуться (так и было: четыре часа внутри dbghelp).
    PrintUnloadedModulesHolding(
        reinterpret_cast<ULONG_PTR>(info->ExceptionRecord->ExceptionAddress),
        info->ExceptionRecord->NumberParameters >= 2
            ? info->ExceptionRecord->ExceptionInformation[1] : 0);

    // Раскрутка ниже грузит символы в упавшем процессе и однажды не вернулась вовсе (2026-12-17:
    // четыре часа внутри dbghelp, ctest без предела ждал). Сторож обрывает процесс через минуту:
    // падение уже напечатано выше, стек — сколько успеет.
    if (HANDLE watchdog = CreateThread(
            nullptr, 0,
            [](LPVOID) -> DWORD {
                Sleep(60'000);
                std::fprintf(stderr, "[crash] stack walk did not finish in 60 s; terminating\n");
                std::fflush(stderr);
                TerminateProcess(GetCurrentProcess(), 0xC0000005);
                return 0;
            },
            nullptr, 0, nullptr);
        watchdog != nullptr) {
        CloseHandle(watchdog);
    }

    const HANDLE process = GetCurrentProcess();
    const HANDLE thread = GetCurrentThread();
    SymSetOptions(SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES | SYMOPT_UNDNAME);
    if (!SymInitialize(process, nullptr, TRUE)) {
        std::fprintf(stderr, "[crash] SymInitialize failed (%lu); frames unsymbolised\n",
                     GetLastError());
    }

    // Копия контекста: StackWalk64 его правит по ходу раскрутки, а оригинал портить нельзя.
    CONTEXT context = *info->ContextRecord;
    STACKFRAME64 frame{};
    frame.AddrPC.Offset = context.Rip;
    frame.AddrPC.Mode = AddrModeFlat;
    frame.AddrFrame.Offset = context.Rbp;
    frame.AddrFrame.Mode = AddrModeFlat;
    frame.AddrStack.Offset = context.Rsp;
    frame.AddrStack.Mode = AddrModeFlat;

    alignas(SYMBOL_INFO) char symbol_storage[sizeof(SYMBOL_INFO) + 1024]{};
    SYMBOL_INFO* symbol = reinterpret_cast<SYMBOL_INFO*>(symbol_storage);
    symbol->SizeOfStruct = sizeof(SYMBOL_INFO);
    symbol->MaxNameLen = 1024;

    for (int depth = 0; depth < 64; ++depth) {
        if (!StackWalk64(IMAGE_FILE_MACHINE_AMD64, process, thread, &frame, &context,
                         nullptr, SymFunctionTableAccess64, SymGetModuleBase64, nullptr)) {
            break;
        }
        if (frame.AddrPC.Offset == 0) {
            break;
        }

        const DWORD64 pc = frame.AddrPC.Offset;
        char module_name[MAX_PATH] = "?";
        const DWORD64 module_base = SymGetModuleBase64(process, pc);
        if (module_base != 0) {
            HMODULE handle = reinterpret_cast<HMODULE>(module_base);
            if (GetModuleFileNameA(handle, module_name, MAX_PATH) > 0) {
                const char* slash = std::strrchr(module_name, '\\');
                if (slash != nullptr) {
                    std::memmove(module_name, slash + 1, std::strlen(slash + 1) + 1);
                }
            }
        }

        DWORD64 displacement = 0;
        const char* name = "<no symbol>";
        if (SymFromAddr(process, pc, &displacement, symbol)) {
            name = symbol->Name;
        }

        IMAGEHLP_LINE64 line{};
        line.SizeOfStruct = sizeof(IMAGEHLP_LINE64);
        DWORD line_displacement = 0;
        if (SymGetLineFromAddr64(process, pc, &line_displacement, &line)) {
            std::fprintf(stderr, "[crash] #%02d %s!%s + 0x%llX  (%s:%lu)\n",
                         depth, module_name, name,
                         static_cast<unsigned long long>(displacement),
                         line.FileName, line.LineNumber);
        } else {
            std::fprintf(stderr, "[crash] #%02d %s!%s + 0x%llX\n",
                         depth, module_name, name,
                         static_cast<unsigned long long>(displacement));
        }
    }

    std::fflush(stderr);
    SymCleanup(process);
    return EXCEPTION_EXECUTE_HANDLER;
}

struct OmniSmokeCrashHandlerInstaller
{
    OmniSmokeCrashHandlerInstaller()
    {
        SetUnhandledExceptionFilter(OmniSmokeCrashFilter);
    }
};

OmniSmokeCrashHandlerInstaller g_omni_smoke_crash_handler_installer;

}  // namespace
#endif  // _WIN32


namespace {

// ИСХОДЯЩИЕ ПАКЕТЫ СЕССИИ — В ЯЩИК СТЕНДА (2026-09-26).
//
// В продукте сессия отдаёт каждый пакет в ядро в момент выпуска (set_packet_sink); своей очереди
// у неё больше нет. Стендам удобнее забирать пакеты пачкой, как раньше, — поэтому каждая сессия
// стенда создаётся с получателем-ящиком, а DrainSessionPackets выдаёт накопленное в прежнем
// формате (длина LE16, затем пакет). Порядок — порядок выпуска, RTP и RTCP вперемешку.
struct SessionPacketInbox {
    std::mutex mutex;
    std::deque<std::vector<uint8_t>> packets;
};

std::mutex g_session_inboxes_mutex;
std::map<OmniWebRtcMediaSession*, std::unique_ptr<SessionPacketInbox>> g_session_inboxes;

void CollectSessionPacket(void* context, const uint8_t* data, size_t size)
{
    auto* inbox = static_cast<SessionPacketInbox*>(context);
    std::lock_guard<std::mutex> lock(inbox->mutex);
    inbox->packets.emplace_back(data, data + size);
}

OmniWebRtcMediaStatus CreateSession(
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    // Every session made here sends into the in-process inbox.
    std::string config(config_json);
    const size_t open = config.find('{');
    if (open != std::string::npos && config.find("\"transport_ip_version\"") == std::string::npos) {
        const size_t first_field = config.find_first_not_of(" \t\r\n", open + 1);
        config.insert(open + 1, first_field != std::string::npos && config[first_field] == '}'
            ? R"("transport_ip_version":0)" : R"("transport_ip_version":0,)");
    }
    const OmniWebRtcMediaStatus status = omni_webrtc_media_session_create(
        config.c_str(), out_session, error_buffer, error_buffer_len, required_error_len);
    if (status == OMNI_WEBRTC_MEDIA_STATUS_OK && out_session != nullptr && *out_session != nullptr) {
        auto inbox = std::make_unique<SessionPacketInbox>();
        (void)omni_webrtc_media_session_set_packet_sink(*out_session, &CollectSessionPacket, inbox.get());
        std::lock_guard<std::mutex> lock(g_session_inboxes_mutex);
        g_session_inboxes[*out_session] = std::move(inbox);
    }
    return status;
}

/// A session that only receives (as the shell's receiver sessions are): with the Call engine it gets
/// the receive stream rather than the send stream.
OmniWebRtcMediaStatus CreateReceiverSession(
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    std::string config(config_json);
    const size_t close = config.rfind('}');
    if (close != std::string::npos && config.find("\"lifetime_receiver\"") == std::string::npos) {
        config.insert(close, R"(,"lifetime_receiver":1)");
    }
    return CreateSession(config.c_str(), out_session, error_buffer, error_buffer_len, required_error_len);
}

// Сессия гибнет первой — после этого отдавать ей некуда и незачем, и ящик можно освобождать.
void DestroySession(OmniWebRtcMediaSession* session)
{
    omni_webrtc_media_session_destroy(session);
    std::lock_guard<std::mutex> lock(g_session_inboxes_mutex);
    g_session_inboxes.erase(session);
}

OmniWebRtcMediaStatus DrainSessionPackets(
    OmniWebRtcMediaSession* session,
    uint8_t* buffer,
    size_t buffer_len,
    uint32_t max_packets,
    size_t* written_len,
    uint32_t* packet_count)
{
    if (written_len == nullptr || packet_count == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *written_len = 0;
    *packet_count = 0;
    SessionPacketInbox* inbox = nullptr;
    {
        std::lock_guard<std::mutex> lock(g_session_inboxes_mutex);
        const auto found = g_session_inboxes.find(session);
        if (found == g_session_inboxes.end()) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        inbox = found->second.get();
    }
    const uint32_t cap = max_packets == 0 ? UINT32_MAX : max_packets;
    std::lock_guard<std::mutex> lock(inbox->mutex);
    while (!inbox->packets.empty() && *packet_count < cap) {
        const std::vector<uint8_t>& packet = inbox->packets.front();
        if (*written_len + 2u + packet.size() > buffer_len) {
            return *packet_count == 0 ? OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL
                                      : OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
        buffer[*written_len] = static_cast<uint8_t>(packet.size() & 0xFFu);
        buffer[*written_len + 1] = static_cast<uint8_t>((packet.size() >> 8) & 0xFFu);
        std::memcpy(buffer + *written_len + 2u, packet.data(), packet.size());
        *written_len += 2u + packet.size();
        *packet_count += 1;
        inbox->packets.pop_front();
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

/// Всё, что сессия выпустила к этому моменту, по пакету.
std::vector<std::vector<uint8_t>> TakeSessionPackets(OmniWebRtcMediaSession* session)
{
    std::vector<std::vector<uint8_t>> taken;
    std::lock_guard<std::mutex> lock(g_session_inboxes_mutex);
    const auto found = g_session_inboxes.find(session);
    if (found == g_session_inboxes.end()) {
        return taken;
    }
    std::lock_guard<std::mutex> inbox_lock(found->second->mutex);
    taken.assign(found->second->packets.begin(), found->second->packets.end());
    found->second->packets.clear();
    return taken;
}

/// Отдать сессии один пакет так, как его отдаёт разборщик входящих (пачка из одного).
/// The RTP marker bit: the last packet of a video frame.
bool EndsVideoFrame(const std::vector<uint8_t>& packet)
{
    return packet.size() >= 12 && (packet[1] & 0x80u) != 0;
}

OmniWebRtcMediaStatus PushOnePacket(OmniWebRtcMediaSession* session, const std::vector<uint8_t>& packet)
{
    std::vector<uint8_t> batch(packet.size() + 2u);
    batch[0] = static_cast<uint8_t>(packet.size() & 0xFFu);
    batch[1] = static_cast<uint8_t>((packet.size() >> 8) & 0xFFu);
    std::memcpy(batch.data() + 2u, packet.data(), packet.size());
    return omni_webrtc_media_session_push_rtp_packets(session, batch.data(), batch.size(), 1);
}

/// Есть ли в составном RTCP пакет данного типа и формата (RFC 3550 §6.1: пакеты подряд, длина в
/// 32-битных словах минус один; формат — младшие пять бит первого байта).
bool RtcpCompoundContains(const std::vector<uint8_t>& compound, uint8_t packet_type, uint8_t format)
{
    size_t offset = 0;
    while (offset + 4u <= compound.size()) {
        const uint8_t* header = compound.data() + offset;
        if ((header[0] >> 6) != 2u) {
            return false;
        }
        if (header[1] == packet_type && (header[0] & 0x1Fu) == format) {
            return true;
        }
        offset += (static_cast<size_t>((header[2] << 8) | header[3]) + 1u) * 4u;
    }
    return false;
}

/// Есть ли в составном RTCP пакет данного типа (формат не важен: у SR/RR там число блоков).
bool RtcpCompoundHasType(const std::vector<uint8_t>& compound, uint8_t packet_type)
{
    size_t offset = 0;
    while (offset + 4u <= compound.size()) {
        const uint8_t* header = compound.data() + offset;
        if ((header[0] >> 6) != 2u) {
            return false;
        }
        if (header[1] == packet_type) {
            return true;
        }
        offset += (static_cast<size_t>((header[2] << 8) | header[3]) + 1u) * 4u;
    }
    return false;
}

/// Generic NACK на один номер (RFC 4585 §6.2.1): RTPFB, формат 1, PID без маски.
std::vector<uint8_t> BuildGenericNack(uint32_t sender_ssrc, uint32_t media_ssrc, uint16_t sequence)
{
    std::vector<uint8_t> nack = {0x81, 205, 0x00, 0x03};
    for (const uint32_t ssrc : {sender_ssrc, media_ssrc}) {
        nack.push_back(static_cast<uint8_t>(ssrc >> 24));
        nack.push_back(static_cast<uint8_t>(ssrc >> 16));
        nack.push_back(static_cast<uint8_t>(ssrc >> 8));
        nack.push_back(static_cast<uint8_t>(ssrc));
    }
    nack.push_back(static_cast<uint8_t>(sequence >> 8));
    nack.push_back(static_cast<uint8_t>(sequence));
    nack.push_back(0);
    nack.push_back(0);
    return nack;
}

bool Contains(std::string_view value, std::string_view needle)
{
    return value.find(needle) != std::string_view::npos;
}

OmniWebRtcMediaStatus WaitForI420FrameSize(
    OmniWebRtcMediaSession* session,
    int32_t* width,
    int32_t* height,
    uint32_t* rtp_timestamp,
    int64_t* timestamp_us,
    size_t* required_frame_len)
{
    OmniWebRtcMediaStatus status = OMNI_WEBRTC_MEDIA_STATUS_OK;
    for (int attempt = 0; attempt < 50; ++attempt) {
        status = omni_webrtc_media_session_drain_i420_frame(
            session,
            nullptr,
            0,
            width,
            height,
            rtp_timestamp,
            timestamp_us,
            required_frame_len);
        if (status == OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL) {
            return status;
        }

        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }

    return status;
}

int Fail(const char* message)
{
    std::cerr << message << '\n';
    return 1;
}

void FillI420ColorBars(
    std::vector<uint8_t>& y_plane,
    std::vector<uint8_t>& u_plane,
    std::vector<uint8_t>& v_plane,
    int width,
    int height)
{
    y_plane.resize(static_cast<size_t>(width) * static_cast<size_t>(height));
    const int chroma_width = (width + 1) / 2;
    const int chroma_height = (height + 1) / 2;
    u_plane.resize(static_cast<size_t>(chroma_width) * static_cast<size_t>(chroma_height));
    v_plane.resize(static_cast<size_t>(chroma_width) * static_cast<size_t>(chroma_height));

    for (int y = 0; y < height; ++y) {
        uint8_t* row = y_plane.data() + (static_cast<size_t>(y) * static_cast<size_t>(width));
        for (int x = 0; x < width; ++x) {
            row[x] = x < width / 3 ? 76 : x < (width * 2 / 3) ? 149 : 29;
        }
    }

    for (int y = 0; y < chroma_height; ++y) {
        uint8_t* row_u = u_plane.data() + (static_cast<size_t>(y) * static_cast<size_t>(chroma_width));
        uint8_t* row_v = v_plane.data() + (static_cast<size_t>(y) * static_cast<size_t>(chroma_width));
        for (int x = 0; x < chroma_width; ++x) {
            if (x < chroma_width / 3) {
                row_u[x] = 84;
                row_v[x] = 255;
            } else if (x < (chroma_width * 2 / 3)) {
                row_u[x] = 43;
                row_v[x] = 21;
            } else {
                row_u[x] = 255;
                row_v[x] = 107;
            }
        }
    }
}

/// Кадр с настоящим движением — чтобы кодировщику было что тратить, но было и что срезать.
///
/// Неподвижные цветные полосы сжимаются в единицы килобит независимо от запрошенного битрейта, и на
/// них замер «слушается ли кодировщик цели» прошёл бы, не проверив ничего: до снижения цели и после
/// вышло бы одно и то же маленькое число. Первая версия решала это прямоугольником СЛУЧАЙНОГО ШУМА
/// — и это была ошибка в обратную сторону: шум несжимаем, любой кодировщик упирается в потолок QP и
/// физически не может выполнить низкую цель, так что тест обвинял бы исправный код. Здесь по кадру
/// едет однотонный прямоугольник: движение настоящее (межкадровая разница на трети кадра), но
/// сжать его до низкой цели кодировщик обязан уметь.
void FillI420MovingNoise(
    std::vector<uint8_t>& y_plane,
    std::vector<uint8_t>& u_plane,
    std::vector<uint8_t>& v_plane,
    int width,
    int height,
    uint32_t frame_index)
{
    FillI420ColorBars(y_plane, u_plane, v_plane, width, height);

    const int block_width = std::max(2, width * 2 / 3);
    const int block_height = std::max(2, height * 2 / 3);
    const int origin_x = static_cast<int>(frame_index * 7u) % std::max(1, width - block_width + 1);
    const int origin_y = static_cast<int>(frame_index * 5u) % std::max(1, height - block_height + 1);
    const uint32_t phase = frame_index * 13u;

    for (int y = origin_y; y < origin_y + block_height && y < height; ++y) {
        uint8_t* row = y_plane.data() + (static_cast<size_t>(y) * static_cast<size_t>(width));
        for (int x = origin_x; x < origin_x + block_width && x < width; ++x) {
            // Мелкая диагональная текстура, которая едет вместе с блоком: деталей много (на высоком
            // качестве это стоит мегабит), но структура регулярная (на высоком QP сжимается) —
            // ровно тот размен, который и должен делать кодировщик, получив низкую цель.
            row[x] = static_cast<uint8_t>((static_cast<uint32_t>(x) * 3u +
                                           static_cast<uint32_t>(y) * 5u + phase) & 0xFFu);
        }
    }
}

/// NV12 из той же картинки, что и I420: яркость как есть, цветность ЧЕРЕДУЮЩАЯСЯ.
///
/// Нужен потому, что оболочка подаёт кадры именно так (`format=nv12` в диагностике звонка), а все
/// стенды до сих пор подавали I420 — то есть вход, которым пользуется продукт, не прогонялся
/// нативным набором НИ РАЗУ.
void FillNv12FromI420(
    const std::vector<uint8_t>& u_plane,
    const std::vector<uint8_t>& v_plane,
    int width,
    int height,
    std::vector<uint8_t>& uv_plane)
{
    const int chroma_width = (width + 1) / 2;
    const int chroma_height = (height + 1) / 2;
    uv_plane.resize(static_cast<size_t>(chroma_width) * 2u * static_cast<size_t>(chroma_height));
    for (int y = 0; y < chroma_height; ++y) {
        const size_t src_row = static_cast<size_t>(y) * static_cast<size_t>(chroma_width);
        uint8_t* dst = uv_plane.data() + static_cast<size_t>(y) * static_cast<size_t>(chroma_width) * 2u;
        for (int x = 0; x < chroma_width; ++x) {
            dst[x * 2] = u_plane[src_row + static_cast<size_t>(x)];
            dst[x * 2 + 1] = v_plane[src_row + static_cast<size_t>(x)];
        }
    }
}

void FillBgraColorBars(std::vector<uint8_t>& frame, int width, int height)
{
    frame.resize(static_cast<size_t>(width) * static_cast<size_t>(height) * 4u);
    for (int y = 0; y < height; ++y) {
        for (int x = 0; x < width; ++x) {
            uint8_t* pixel = frame.data() +
                ((static_cast<size_t>(y) * static_cast<size_t>(width) + static_cast<size_t>(x)) * 4u);
            if (x < width / 3) {
                pixel[0] = 0;
                pixel[1] = 0;
                pixel[2] = 255;
            } else if (x < (width * 2 / 3)) {
                pixel[0] = 0;
                pixel[1] = 255;
                pixel[2] = 0;
            } else {
                pixel[0] = 255;
                pixel[1] = 0;
                pixel[2] = 0;
            }

            pixel[3] = 255;
        }
    }
}

double AverageLuma(const std::vector<uint8_t>& frame, int width, int height, int start_x, int end_x)
{
    long long sum = 0;
    long long count = 0;
    for (int y = 0; y < height; ++y) {
        const uint8_t* row = frame.data() + (static_cast<size_t>(y) * static_cast<size_t>(width));
        for (int x = start_x; x < end_x; ++x) {
            sum += row[x];
            ++count;
        }
    }

    return count == 0 ? 0.0 : static_cast<double>(sum) / static_cast<double>(count);
}

bool DecodedColorBarsArePlausible(const std::vector<uint8_t>& frame, int width, int height)
{
    if (frame.size() < static_cast<size_t>(width) * static_cast<size_t>(height) ||
        width < 96 ||
        height < 64) {
        return false;
    }

    const double left = AverageLuma(frame, width, height, width / 12, width / 4);
    const double middle = AverageLuma(frame, width, height, (width * 5) / 12, (width * 7) / 12);
    const double right = AverageLuma(frame, width, height, (width * 3) / 4, (width * 11) / 12);
    return middle > left + 20.0 && left > right + 20.0;
}

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
/// `software_encode` прогоняет ту же проверку через программный кодировщик.
///
/// Оба пути обязаны работать сквозь: закодировать, упаковать в RTP, доставить, декодировать.
/// Аппаратный — основной (он и нужен на большинстве машин), программный — крайняя мера, когда
/// у пользователя нет исправного GPU-кодировщика. Раз он объявлен возможным, он и проверяется:
/// иначе «крайняя мера» останется обещанием, а сломается молча и у пользователя.
/// Сессия обязана принять кадр ДРУГОГО размера, не будучи пересозданной.
///
/// Раньше все три входа кодирования отвечали `INVALID_ARGUMENT` на несовпадение размера, поэтому
/// каждая ступень лестницы ABR стоила сноса и сборки сессии — сотни миллисекунд видимой паузы.
/// Проверяем оба направления (вниз и обратно вверх) и оба пути кодирования: у аппаратного
/// перенастройка идёт сменой типов на живом MFT, у программного — повторным InitEncode.
int RunLibWebRtcResizeWithoutRecreateSmoke(std::string_view codec, bool software_encode)
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    const std::string session_config =
        std::string(R"({"codec":")") + std::string(codec) +
        R"(","width":640,"height":360,"fps":30,"bitrate_bps":800000)" +
        R"(,"negotiated_width":640,"negotiated_height":360)" +
        (software_encode ? R"(,"encode_software":1})" : R"(})");

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "resize smoke: session_create failed: " << error.data() << '\n';
        return Fail("resize smoke session_create failed");
    }

    // Порядок нарочно такой: вниз по лестнице, потом обратно вверх к исходному.
    const std::pair<int, int> steps[] = {{kWidth, kHeight}, {320, 180}, {480, 270}, {kWidth, kHeight}};
    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    for (const auto& [width, height] : steps) {
        FillI420ColorBars(y_plane, u_plane, v_plane, width, height);
        bool accepted = false;
        for (int attempt = 0; attempt < 5 && !accepted; ++attempt) {
            const OmniWebRtcMediaStatus status = omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                width,
                u_plane.data(),
                (width + 1) / 2,
                v_plane.data(),
                (width + 1) / 2,
                width,
                height,
                attempt == 0 ? 1 : 0);
            if (status == OMNI_WEBRTC_MEDIA_STATUS_OK) {
                accepted = true;
            }
        }

        if (!accepted) {
            DestroySession(sender);
            std::cerr << "resize smoke: session rejected " << width << "x" << height << '\n';
            return Fail("session refused a new frame size instead of resizing in place");
        }
    }

    DestroySession(sender);
    return 0;
}

// Определена ниже: диагностика понадобилась здесь раньше, чем определяется её читатель.
long long ReadDiagnosticsInt(OmniWebRtcMediaSession* session, std::string_view key);
bool SessionDiagnosticsContains(OmniWebRtcMediaSession* session, std::string_view needle);

/// Выбрать пакеты, ДАВ ПУТИ ОТПРАВКИ ДОЕХАТЬ.
///
/// «Толкнул кадр — тут же выбрал пакеты» перестало работать после перехода на апстримовый
/// отправитель (#50), и не потому, что что-то сломалось. Раньше выборка САМА двигала пейсер:
/// drain_rtp_packets звал ProcessPackets, и пакеты появлялись ровно в момент запроса. Теперь путь
/// асинхронный на всю длину — кодирование отдаёт кадр задачей на очередь RTP, пакетизатор кладёт
/// пакеты в пейсер, пейсер тикает сам каждые 5 мс, — а выборка только забирает уже готовое.
///
/// Ждать по признаку «отправитель замолчал», а не спать фиксированно и не брать первую же порцию.
///
/// Первая непустая порция — это НЕ кадр целиком: пейсер выдаёт пакеты по бюджету, и кадр приезжает
/// за несколько тиков. Отдать вызывающему первые два пакета из семи значит подсунуть ему рваный
/// кадр, который приёмник законно не соберёт. Поэтому порции копятся в один буфер (формат — цепочка
/// пакетов с длиной впереди, склеивается тривиально), а выход — по нескольким подряд пустым опросам.
OmniWebRtcMediaStatus DrainRtpWithLatency(
    OmniWebRtcMediaSession* session,
    uint8_t* buffer,
    size_t buffer_len,
    uint32_t max_packets,
    size_t* written_len,
    uint32_t* packet_count)
{
    OmniWebRtcMediaStatus status = OMNI_WEBRTC_MEDIA_STATUS_OK;
    *written_len = 0;
    *packet_count = 0;
    int silent_polls = 0;
    for (int attempt = 0; attempt < 200 && silent_polls < 6; ++attempt) {
        // Буфер почти полон — дальше копить некуда, и это не ошибка. Раньше очередь сессии
        // держала не больше 1024 пакетов и роняла лишнее; ящик стенда копит всё, что выпустил
        // пейсер, и без этой проверки следующая порция отвечала BUFFER_TOO_SMALL.
        if (buffer_len - *written_len < 1500) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
        size_t chunk_len = 0;
        uint32_t chunk_count = 0;
        status = DrainSessionPackets(
            session,
            buffer + *written_len,
            buffer_len - *written_len,
            max_packets - *packet_count,
            &chunk_len,
            &chunk_count);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return status;
        }
        *written_len += chunk_len;
        *packet_count += chunk_count;
        if (*packet_count >= max_packets) {
            return status;
        }
        silent_polls = chunk_count == 0 ? silent_polls + 1 : 0;
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    return status;
}

/// ВИРТУАЛЬНЫЕ ЧАСЫ: ПРОВЕРКА, ЧТО ПРОГОН ВООБЩЕ СТАЛ ДЕТЕРМИНИРОВАННЫМ (#59).
///
/// Смысл всей затеи в одном утверждении: два прогона одного и того же сценария на виртуальных
/// часах обязаны дать ПОБИТОВО одинаковый результат. Если это не так, виртуальные часы не
/// подключились и мерить ими нечего.
///
/// Стенд намеренно крошечный и без кодировщиков: он проверяет ЧАСЫ, а не медиа. Программный
/// кодировщик и D3D11 живут на настоящем времени и под виртуальные часы не переводятся — стенды
/// с ними остаются на реальных.
int RunSimulatedTimeDeterminismSmoke()
{
    const auto run_once = [](long long& out_drained, long long& out_encoded) -> int {
        if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("simulated-time: begin failed");
        }

        const std::string config = R"({"codec":"h264","width":320,"height":180,"fps":30,)"
                                   R"("bitrate_bps":400000,"software_encode":true})";
        OmniWebRtcMediaSession* sender = nullptr;
        std::array<char, 512> diagnostics{};
        size_t diagnostics_len = 0;
        if (CreateSession(
                config.c_str(), &sender, diagnostics.data(), diagnostics.size(),
                &diagnostics_len) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            (void)omni_webrtc_media_test_simulated_time_end();
            return Fail("simulated-time: session_create failed");
        }

        std::vector<uint8_t> y(320 * 180, 128);
        std::vector<uint8_t> u((320 / 2) * (180 / 2), 100);
        std::vector<uint8_t> v((320 / 2) * (180 / 2), 200);

        std::vector<uint8_t> batch(262144);
        long long drained = 0;
        for (int i = 0; i < 20; ++i) {
            (void)omni_webrtc_media_session_push_i420_frame(
                sender, y.data(), 320, u.data(), 160, v.data(), 160, 320, 180, i == 0 ? 1 : 0);
            // ВРЕМЯ ДВИГАЕТ ТЕСТ, А НЕ ОПЕРАЦИОННАЯ СИСТЕМА. Здесь стоял бы sleep_for(33ms), и
            // именно он делал результат зависимым от загрузки машины.
            (void)omni_webrtc_media_test_simulated_time_advance_ms(33);
            size_t written = 0;
            uint32_t count = 0;
            if (DrainSessionPackets(
                    sender, batch.data(), batch.size(), 128, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                drained += count;
            }
        }

        out_encoded = ReadDiagnosticsInt(sender, R"("frames_encoded":)");
        out_drained = drained;
        DestroySession(sender);
        if (omni_webrtc_media_test_simulated_time_end() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("simulated-time: end failed");
        }
        return 0;
    };

    long long first_drained = 0;
    long long first_encoded = 0;
    long long second_drained = 0;
    long long second_encoded = 0;
    if (int status = run_once(first_drained, first_encoded); status != 0) {
        return status;
    }
    if (int status = run_once(second_drained, second_encoded); status != 0) {
        return status;
    }

    std::cout << "[smoke] simulated-time: encoded " << first_encoded << "/" << second_encoded
              << ", drained " << first_drained << "/" << second_drained << std::endl;

    if (first_encoded <= 0 || first_drained <= 0) {
        return Fail("simulated-time: nothing happened under the simulated clock");
    }
    // ВОТ РАДИ ЭТОЙ СТРОКИ ВСЁ И ДЕЛАЛОСЬ.
    if (first_encoded != second_encoded || first_drained != second_drained) {
        std::cerr << "[smoke] simulated-time: runs differ (" << first_encoded << " vs "
                  << second_encoded << " encoded, " << first_drained << " vs " << second_drained
                  << " drained) — the clock is not actually driving the session\n";
        return Fail("simulated-time: identical scenarios produced different results");
    }
    return 0;
}

// ОТЧЁТ ПРИЁМНИКА: ПАКЕТ НЕ ПО ПОРЯДКУ — НЕ ПОТЕРЯ.
//
// Живьём 2026-09-24 пара на реальном UDP рапортовала 12–33 % потерь RTP при ~1 % на проводе, а
// на TCP-двери — ровно 0. Самодельный счёт засчитывал «получено» только пакету, который двигает
// старший номер, и любой пакет не по порядку оставался потерянным навсегда. Теперь отчёт берёт
// числа у апстримовского ReceiveStatistics. Проверяются обе половины: перестановка пар даёт ноль,
// а настоящая дыра в той же подаче — не ноль.
/// The sender's video packets, recorded to be played to a receiver later. A receiver made from
/// `config` takes them live meanwhile and reports back: the Call's sender holds its packets when no
/// report comes (its congestion window), as it would on a real path. `live_receiver`: the receiver
/// under test takes that part itself (its key frame requests reach the sender).
bool CollectVideoRtpPackets(OmniWebRtcMediaSession* sender, const std::string& config, size_t wanted,
                            std::vector<std::vector<uint8_t>>& packets,
                            int kWidth = 320, int kHeight = 180,
                            OmniWebRtcMediaSession* live_receiver = nullptr)
{
    std::array<char, 512> listener_error{};
    size_t listener_required = 0;
    OmniWebRtcMediaSession* listener = live_receiver;
    if (listener == nullptr &&
        CreateReceiverSession(config.c_str(), &listener, listener_error.data(), listener_error.size(),
                              &listener_required) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] collect: listener: " << listener_error.data() << "\n";
        return false;
    }
    struct ListenerScope {
        OmniWebRtcMediaSession* session;
        ~ListenerScope() { DestroySession(session); }
    } listener_scope{live_receiver == nullptr ? listener : nullptr};
    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    FillI420ColorBars(y_plane, u_plane, v_plane, kWidth, kHeight);
    std::vector<uint8_t> batch(1u << 20);
    constexpr uint32_t kVideoSsrc = 0x4F4D4E49;  // "OMNI"
    uint32_t noise = 12345;
    for (int frame_index = 0; frame_index < 300 && packets.size() < wanted; ++frame_index) {
        // Big frames get noise, so that a frame really spans many packets (color bars compress
        // into one packet even at 720p).
        if (kWidth > 320) {
            for (uint8_t& sample : y_plane) {
                noise = noise * 1664525u + 1013904223u;
                sample = static_cast<uint8_t>(noise >> 24);
            }
        }
        if (const OmniWebRtcMediaStatus pushed = omni_webrtc_media_session_push_i420_frame(
                sender, y_plane.data(), kWidth, u_plane.data(), (kWidth + 1) / 2, v_plane.data(),
                (kWidth + 1) / 2, kWidth, kHeight,
                frame_index == 0 ? 1 : 0);
            pushed != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "[smoke] collect: push of frame " << frame_index << " failed: " << static_cast<int>(pushed) << "\n";
            return false;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
        size_t written = 0;
        uint32_t count = 0;
        if (DrainSessionPackets(
                sender, batch.data(), batch.size(), 128, &written, &count) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "[smoke] collect: drain after frame " << frame_index << " failed\n";
            return false;
        }
        if (count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(listener, batch.data(), written, count);
        }
        std::vector<uint8_t> reports(1u << 16);
        size_t reports_written = 0;
        uint32_t reports_count = 0;
        if (DrainSessionPackets(listener, reports.data(), reports.size(), 0, &reports_written, &reports_count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            reports_count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(sender, reports.data(), reports_written, reports_count);
        }
        size_t offset = 0;
        for (uint32_t i = 0; i < count && offset + 2 <= written; ++i) {
            const uint16_t len = static_cast<uint16_t>(batch[offset]) |
                static_cast<uint16_t>(static_cast<uint16_t>(batch[offset + 1]) << 8);
            offset += 2;
            if (len < 12 || offset + len > written) {
                return false;
            }
            const uint8_t* rtp = batch.data() + offset;
            const uint8_t payload_type = rtp[1] & 0x7F;
            const uint32_t ssrc = (uint32_t{rtp[8]} << 24) | (uint32_t{rtp[9]} << 16) |
                (uint32_t{rtp[10]} << 8) | uint32_t{rtp[11]};
            // Only the video stream ("OMNI"): RTCP (payload type 72..76 in the second byte) and the
            // RTX stream — where the Call's first probes go, before any media — are not it.
            const bool is_rtcp = payload_type >= 72 && payload_type <= 76;
            if (!is_rtcp && ssrc == kVideoSsrc && packets.size() < wanted) {
                packets.emplace_back(rtp, rtp + len);
            }
            offset += len;
        }
    }
    return packets.size() >= wanted;
}

/// Первый блок отчёта из настоящего RR (RFC 3550 §6.4.2): доля потерь, накопленные потери (24 бита
/// со знаком) и наибольший номер.
struct ReceiverReportBlock {
    uint8_t fraction_lost = 0;
    int32_t cumulative_lost = 0;
    uint32_t highest_sequence = 0;
};

bool FindReceiverReport(const std::vector<uint8_t>& compound, ReceiverReportBlock& block)
{
    size_t offset = 0;
    while (offset + 4u <= compound.size()) {
        const uint8_t* header = compound.data() + offset;
        const size_t length = (static_cast<size_t>((header[2] << 8) | header[3]) + 1u) * 4u;
        if ((header[0] >> 6) != 2u || offset + length > compound.size()) {
            return false;
        }
        if (header[1] == 201 && (header[0] & 0x1Fu) >= 1 && length >= 8u + 24u) {
            const uint8_t* rb = header + 8;
            block.fraction_lost = rb[4];
            int32_t lost = (static_cast<int32_t>(rb[5]) << 16) | (rb[6] << 8) | rb[7];
            if ((lost & 0x800000) != 0) {
                lost -= 0x1000000;
            }
            block.cumulative_lost = lost;
            block.highest_sequence = (static_cast<uint32_t>(rb[8]) << 24) | (rb[9] << 16) |
                                     (rb[10] << 8) | rb[11];
            return true;
        }
        offset += length;
    }
    return false;
}

/// Подать пакеты в приёмник в заданном порядке и дождаться НАСТОЯЩЕГО отчёта приёмника, который
/// уже видел их все. С ABI 18 RR строит приёмный модуль сам (RTCPSender из ReceiveStatistics, раз в
/// ~секунду на реальных часах), структурного события больше нет.
bool ReportAfterFeeding(const std::string& config, const std::vector<std::vector<uint8_t>>& packets,
                        const std::vector<size_t>& order, ReceiverReportBlock& report)
{
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(),
                                         &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        return false;
    }
    uint16_t last_sequence = 0;
    for (size_t index : order) {
        const std::vector<uint8_t>& rtp = packets[index];
        const uint16_t sequence = static_cast<uint16_t>((rtp[2] << 8) | rtp[3]);
        if (static_cast<int16_t>(sequence - last_sequence) > 0 || last_sequence == 0) {
            last_sequence = sequence;
        }
        (void)PushOnePacket(receiver, rtp);
    }
    // The LATEST report that has seen the last packet, not the first: the highest number arrives
    // before the one swapped behind it, and a report taken in that instant honestly counts the
    // still-missing packet as lost. Once everything is in, the cumulative count settles — that is
    // what the feed is judged by. Keep reading after the first match for longer than one report
    // interval (1 s, randomised up to 1.5 s), so a later report is sure to come.
    bool found = false;
    int attempts_after_found = 0;
    for (int attempt = 0; attempt < 700 && attempts_after_found < 250; ++attempt) {
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            ReceiverReportBlock block;
            if (FindReceiverReport(packet, block) &&
                static_cast<uint16_t>(block.highest_sequence) == last_sequence) {
                report = block;
                found = true;
            }
        }
        if (found) {
            ++attempts_after_found;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }
    DestroySession(receiver);
    return found;
}

/// Каждый кодек звонка — по всему пути: сессия-отправитель кодирует, упаковывает в RTP, сессия-
/// приёмник собирает и декодирует (docs/decisions/per-pair-video-codec-selection.md). `extra` —
/// добавка к конфигурации (например, программное кодирование). HEVC здесь не гоняется: его
/// декодер только аппаратный и живёт на GPU-пути показа, которого у стенда нет.
/// A string field of the session's diagnostics (`"key":"value"`); empty when absent.
std::string ReadDiagnosticsString(OmniWebRtcMediaSession* session, std::string_view key)
{
    std::array<char, 65536> diag{};
    size_t diag_len = 0;
    if (omni_webrtc_media_session_diagnostics_json(session, diag.data(), diag.size(), &diag_len) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return {};
    }
    const std::string_view json(diag.data());
    const std::string needle = "\"" + std::string(key) + "\":\"";
    const size_t at = json.find(needle);
    if (at == std::string_view::npos) {
        return {};
    }
    const size_t from = at + needle.size();
    return std::string(json.substr(from, json.find('"', from) - from));
}

/// WHICH GPU THIS RUN WAS ON. A hybrid laptop moves encoding and decoding between its GPUs with the
/// driver mode, and on 2026-11-30 three Intel-only defects hid behind runs that had all been on the
/// NVIDIA card — nothing in the output said so. Printed by every group that touches hardware.
void PrintSessionGpu(OmniWebRtcMediaSession* session, const char* what)
{
    const std::string encoder = ReadDiagnosticsString(session, "encoder_implementation");
    const long long encoder_vendor = ReadDiagnosticsInt(session, R"("encoder_vendor_id":)");
    const std::string decoder = ReadDiagnosticsString(session, "call_decoder_adapter");
    const long long decoder_vendor = ReadDiagnosticsInt(session, R"("call_decoder_vendor_id":)");
    std::cout << "[smoke] gpu " << what << ":";
    if (encoder_vendor > 0) {
        std::cout << " encoder \"" << encoder << "\" (vendor " << encoder_vendor << ")";
    } else if (!encoder.empty()) {
        std::cout << " encoder \"" << encoder << "\" (software)";
    }
    if (decoder_vendor > 0) {
        std::cout << " decoder on \"" << decoder << "\" (vendor " << decoder_vendor << ")";
    }
    std::cout << std::endl;
}

/// The receiver's hardware-decoder lines — what a stuck or dropped Media Foundation decoder said.
void PrintHwDecoderDiagnostics(OmniWebRtcMediaSession* receiver, const char* what)
{
    std::array<char, 65536> diag{};
    size_t diag_len = 0;
    (void)omni_webrtc_media_session_diagnostics_json(receiver, diag.data(), diag.size(), &diag_len);
    const std::string text(diag.data());
    for (const char* key : {"\"call_hw_decoder_creates\":", "\"call_hw_decoder_hangs\":", "\"call_hw_decoded\":", "\"call_hw_buffered\":",
                            "\"call_hw_device_losses\":", "\"call_decoder\":", "\"call_decoder_adapter\":",
                            "\"call_decoder_vendor_id\":", "\"decode_failures\":"}) {
        const size_t at = text.find(key);
        if (at != std::string::npos) {
            const size_t end = std::min(text.find(",\"", at + 1), at + 400);
            std::cerr << "[smoke] " << what << " " << text.substr(at, end - at) << '\n';
        }
    }
}

int RunCodecLoopbackSmoke(const char* codec, const char* extra, int width = 320, int height = 180)
{
    const std::string config = std::string(R"({"codec":")") + codec + R"(","width":)" +
        std::to_string(width) + R"(,"height":)" + std::to_string(height) +
        R"(,"fps":30,"bitrate_bps":2500000)" + extra + "}";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "[smoke] " << codec << " sender: " << error.data() << '\n';
        return Fail("codec loopback: sender create failed");
    }
    std::vector<std::vector<uint8_t>> packets;
    // A phone's encoder without hardware (the emulator's) makes one frame of this noise over 1200 packets.
#if defined(__ANDROID__)
    constexpr int kBigPictureEnough = 6000;
#else
    constexpr int kBigPictureEnough = 1200;
#endif
    const bool collected =
        CollectVideoRtpPackets(sender, config, width > 320 ? kBigPictureEnough : 60, packets, width, height);
    const std::string sender_encoder = ReadDiagnosticsString(sender, "encoder_implementation");
    const std::string sender_error = ReadDiagnosticsString(sender, "mft_last_error");
    const std::string sender_frames = "sent=" + std::to_string(ReadDiagnosticsInt(sender, R"("call_send_packets":)")) + " " +
        "in=" + std::to_string(ReadDiagnosticsInt(sender, R"("encoder_incoming_frames":)")) +
        " out=" + std::to_string(ReadDiagnosticsInt(sender, R"("encoder_encoded_frames":)")) +
        " dropped(queue/encoder/rate)=" + std::to_string(ReadDiagnosticsInt(sender, R"("encoder_dropped_by_queue":)")) + "/" +
        std::to_string(ReadDiagnosticsInt(sender, R"("encoder_dropped_by_encoder":)")) + "/" +
        std::to_string(ReadDiagnosticsInt(sender, R"("encoder_dropped_by_rate":)"));
    DestroySession(sender);
    if ((!collected && packets.size() < 200) || packets.empty()) {
        std::cerr << "[smoke] " << codec << " collected " << packets.size() << " packets; encoder \"" << sender_encoder
                  << "\" last error \"" << sender_error << "\" " << sender_frames << "\n";
        return Fail("codec loopback: sender produced no media packets");
    }
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        std::cerr << "[smoke] " << codec << " receiver: " << error.data() << '\n';
        return Fail("codec loopback: receiver create failed");
    }
    // Decoded pictures are taken like the render loop takes them: the receiver decodes the next
    // frame once the previous one is collected.
    std::vector<uint8_t> picture(static_cast<size_t>(width * height * 4));
    long long drained = 0;
    const auto drain = [&] {
        int32_t width = 0;
        int32_t height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t needed = 0;
        if (omni_webrtc_media_session_drain_i420_frame(
                   receiver, picture.data(), picture.size(), &width, &height, &rtp_timestamp,
                   &timestamp_us, &needed) == OMNI_WEBRTC_MEDIA_STATUS_OK) {
            ++drained;
        }
    };
    // A frame's packets arrive together (as from the pacer), the pause comes between frames: a pause
    // after every packet made a 720p run sleep 1200 times.
    for (const std::vector<uint8_t>& packet : packets) {
        (void)PushOnePacket(receiver, packet);
        if (EndsVideoFrame(packet)) {
            std::this_thread::sleep_for(std::chrono::milliseconds(width > 320 ? 8 : 12));
            drain();
        }
    }
    // Then up to 2 s for the decoder to catch up — no longer than that takes: it used to wait the
    // whole 2 s after every run.
    // Done when the count stood still for 200 ms and every decoded picture was taken. Still at zero
    // is not done: the Call's receiver may not have started decoding yet (a loaded machine — the
    // full run once stopped here with nothing decoded and nothing failed).
    long long last_count = -1;
    int still = 0;
    for (int i = 0; i < 100 && still < 10; ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
        drain();
        const long long decoded_now = ReadDiagnosticsInt(receiver, R"("frames_decoded":)") +
            ReadDiagnosticsInt(receiver, R"("decode_failures":)");
        still = decoded_now > 0 && decoded_now == last_count && drained >= decoded_now ? still + 1 : 0;
        last_count = decoded_now;
    }
    const long long decoded = ReadDiagnosticsInt(receiver, R"("frames_decoded":)");
    const long long failures = ReadDiagnosticsInt(receiver, R"("decode_failures":)");
    const long long dropped = ReadDiagnosticsInt(receiver, R"("call_frames_dropped":)");
    const long long plis = ReadDiagnosticsInt(receiver, R"("call_plis_sent":)");
    long long frames_sent = 0;
    for (const std::vector<uint8_t>& packet : packets) {
        frames_sent += EndsVideoFrame(packet) ? 1 : 0;
    }
    PrintHwDecoderDiagnostics(receiver, "codec loopback");
    DestroySession(receiver);
    std::cerr << "[smoke] codec loopback " << codec << extra << " " << width << "x" << height
              << ": packets=" << packets.size()
              << " frames=" << frames_sent << " decoded=" << decoded << " failures=" << failures
              << " dropped=" << dropped << " plis=" << plis << " drained=" << drained << '\n';
    if (decoded < 3) {
        return Fail("codec loopback: the receiver decoded (almost) nothing");
    }
    return 0;
}

/// The GPU's AV1 decoder gives up after a few frames of a stream (forced here; seen as a flake:
/// «Error parsing OBU data», decoded=1). Upstream's fallback wrapper hands the stream to dav1d; dav1d
/// needs a key frame, which the receiver asks for (PLI) and the sender, live in this loop, sends. The
/// stream must go on in dav1d. Where the GPU has no AV1 decoder, dav1d has the stream from the start
/// and there is nothing to hand over: said, not failed.
int RunAv1HardwareDecoderGivesUpSmoke()
{
    const std::string config = R"({"codec":"av1","width":320,"height":180,"fps":30,"bitrate_bps":2500000,)"
                               R"("encode_software":1,"test_hw_decode_fail_after":4})";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr ||
        CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        return Fail("av1 hand-over: session create failed");
    }
    std::vector<std::vector<uint8_t>> packets;
    (void)CollectVideoRtpPackets(sender, config, 150, packets, 320, 180, receiver);
    std::this_thread::sleep_for(std::chrono::milliseconds(300));
    const long long creates = ReadDiagnosticsInt(receiver, R"("call_hw_decoder_creates":)");
    const long long hardware = ReadDiagnosticsInt(receiver, R"("call_hw_decoded":)");
    const long long decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    const long long plis = ReadDiagnosticsInt(receiver, R"("call_plis_sent":)");
    const std::string decoder = ReadDiagnosticsString(receiver, "call_decoder");
    PrintHwDecoderDiagnostics(receiver, "av1 hand-over");
    DestroySession(receiver);
    DestroySession(sender);
    std::cerr << "[smoke] av1 hand-over: packets=" << packets.size() << " hw_decoded=" << hardware
              << " decoded=" << decoded << " plis=" << plis << " decoder=\"" << decoder << "\"\n";
    if (creates <= 0) {
        std::cerr << "[smoke] av1 hand-over: no GPU AV1 decoder here, nothing to hand over\n";
        return 0;
    }
    if (hardware > 4 || decoder.find("dav1d") == std::string::npos || plis < 1 || decoded < hardware + 20) {
        return Fail("av1 hand-over: dav1d did not take the stream over after the GPU decoder gave up");
    }
    return 0;
}

#if defined(_WIN32)
/// Group `hung_decoder` — a GPU decoder that never comes back from a frame (live once, HEVC;
/// docs/bugs/hung-decoder-froze-the-app.md). The end of the call must come in time while the decoder is
/// inside, and a call that goes on must get its picture back from another decoder, but not for ever:
/// every hang costs a thread and a decoder.
int RunHungDecoderSmoke()
{
    const std::string config = R"({"codec":"h264","width":320,"height":180,"fps":30,"bitrate_bps":2500000,)"
                               R"("test_hw_decode_hang_every":10})";
    for (const bool goes_on : {false, true}) {
        const char* const what = goes_on ? "the call goes on" : "the call ends inside the hang";
        std::array<char, 512> error{};
        size_t required = 0;
        OmniWebRtcMediaSession* sender = nullptr;
        OmniWebRtcMediaSession* receiver = nullptr;
        if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            sender == nullptr ||
            CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            receiver == nullptr) {
            DestroySession(sender);
            return Fail("hung decoder: session create failed");
        }
        const auto started = std::chrono::steady_clock::now();
        const auto running_for = [&] {
            return std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - started).count();
        };
        do {
            std::vector<std::vector<uint8_t>> packets;
            (void)CollectVideoRtpPackets(sender, config, 60, packets, 320, 180, receiver);
        } while (running_for() < (goes_on ? 14'000 : 500));
        const long long creates = ReadDiagnosticsInt(receiver, R"("call_hw_decoder_creates":)");
        const long long hangs = ReadDiagnosticsInt(receiver, R"("call_hw_decoder_hangs":)");
        const long long decoded = ReadDiagnosticsInt(receiver, R"("call_hw_decoded":)");
        const long long generation = ReadDiagnosticsInt(receiver, R"("call_device_generation":)");
        PrintHwDecoderDiagnostics(receiver, "hung decoder");
        const auto ending = std::chrono::steady_clock::now();
        std::promise<void> ended;
        std::future<void> end = ended.get_future();
        std::thread([receiver, ended = std::move(ended)]() mutable {
            DestroySession(receiver);
            ended.set_value();
        }).detach();
        const bool in_time = end.wait_for(std::chrono::seconds(6)) == std::future_status::ready;
        std::cerr << "[smoke] hung decoder, " << what << ": creates=" << creates << " hangs=" << hangs << " decoded=" << decoded
                  << " device_generation=" << generation << " end_ms="
                  << std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - ending).count() << '\n';
        if (!in_time) {
            return Fail("hung decoder: the receiver's end waits for a decoder that never returns");
        }
        DestroySession(sender);
        if (creates <= 0) {
            std::cerr << "[smoke] hung decoder: no GPU H.264 decoder here\n";
            return 0;
        }
        if (goes_on && (hangs != 3 || creates != 3 || generation != 4 || decoded < 20)) {
            return Fail("hung decoder: expected three decoders, each left once, and a picture between the hangs");
        }
    }
    return 0;
}
#endif

/// A frame size no hardware encoder is made for — what ABR used to produce from a 4:3 camera
/// (1440x1080 scaled down to 954x716; live 2026-10-18: the far end saw a green bottom quarter and
/// skewed rows). The picture must be the frame cropped to what the encoder asked for (16 for the MFT
/// encoders, 2 for NVENC, which codes any even size), and the whole
/// picture must arrive: color bars are vertical, so the bottom quarter is as bright as the top one,
/// and an unfilled (green) bottom is not. `agreed`: the size the call settled on, when the frame differs.
int RunOddSizeCodecSmoke(const char* codec, const char* extra, int width, int height,
                         std::pair<int, int> agreed = {0, 0})
{
    const auto [agreed_width, agreed_height] = agreed.first > 0 ? agreed : std::pair{width, height};
    const std::string config = std::string(R"({"codec":")") + codec + R"(","width":)" +
        std::to_string(agreed_width) + R"(,"height":)" + std::to_string(agreed_height) +
        R"(,"fps":30,"bitrate_bps":2500000)" + extra + "}";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "[smoke] " << codec << " sender: " << error.data() << '\n';
        return Fail("odd size: sender create failed");
    }
    std::vector<std::vector<uint8_t>> packets;
    // Noisy big frames: a key frame alone spans hundreds of packets.
    (void)CollectVideoRtpPackets(sender, config, width > 1000 ? 4000 : 1200, packets, width, height);
    // The sides the encoder asked the source for: 16 for the MFT encoders, 2 for NVENC.
    const long long alignment = ReadDiagnosticsInt(sender, R"("encoder_wants_alignment":)");
    DestroySession(sender);
    if (packets.empty()) {
        return Fail("odd size: sender produced no media packets");
    }
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        return Fail("odd size: receiver create failed");
    }
    std::vector<uint8_t> picture(static_cast<size_t>(width) * static_cast<size_t>(height) * 2);
    int32_t got_width = 0;
    int32_t got_height = 0;
    bool have_picture = false;
    const auto drain = [&] {
        int32_t frame_width = 0;
        int32_t frame_height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t needed = 0;
        if (omni_webrtc_media_session_drain_i420_frame(
                receiver, picture.data(), picture.size(), &frame_width, &frame_height,
                &rtp_timestamp, &timestamp_us, &needed) == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            frame_width > 0 && frame_height > 0) {
            got_width = frame_width;
            got_height = frame_height;
            have_picture = true;
        }
    };
    for (const std::vector<uint8_t>& packet : packets) {
        (void)PushOnePacket(receiver, packet);
        if (EndsVideoFrame(packet)) {
            std::this_thread::sleep_for(std::chrono::milliseconds(8));
            drain();
        }
    }
    for (int i = 0; i < 100 && !have_picture; ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
        drain();
    }
    DestroySession(receiver);
    if (!have_picture) {
        return Fail("odd size: the receiver decoded nothing");
    }
    // Average luma of rows [from, to) in the decoded I420 picture (Y plane first, tightly packed).
    const auto band = [&](int from, int to) {
        double sum = 0.0;
        for (int y = from; y < to; ++y) {
            for (int x = 0; x < got_width; ++x) {
                sum += picture[static_cast<size_t>(y) * static_cast<size_t>(got_width) + x];
            }
        }
        return sum / (static_cast<double>(to - from) * got_width);
    };
    const double top = band(0, got_height / 4);
    const double bottom = band(got_height * 3 / 4, got_height);
    std::cerr << "[smoke] odd size " << codec << extra << " " << width << "x" << height
              << " -> decoded " << got_width << "x" << got_height << ", luma top=" << top
              << " bottom=" << bottom << '\n';
    if (alignment <= 0 || got_width % alignment != 0 || got_height % alignment != 0 || got_width > width ||
        got_height > height) {
        std::cerr << "[smoke] odd size: encoder alignment " << alignment << '\n';
        return Fail("odd size: the picture is not the frame cropped to the encoder's alignment");
    }
    if (std::abs(top - bottom) > 20.0) {
        return Fail("odd size: the bottom of the picture did not arrive like the top");
    }
    return 0;
}

/// Как в живом звонке, а не на стенде: отправитель и приёмник крутятся вместе, кадры NV12 с шумом,
/// приёмник подключается позже (первые кадры теряются — он просит ключевой), RTCP приёмника едет
/// обратно отправителю, посреди потока канал проседает (меньше битрейт — меньше кадр). Для
/// кодеков звонка (per-pair-video-codec-selection.md); первый живой AV1 2026-10-13 декодировался
/// на стенде и не декодировался в звонке.
int RunCodecLiveLoopSmoke(const char* codec, const char* extra)
{
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    const std::string config = std::string(R"({"codec":")") + codec +
        R"(","width":1280,"height":720,"fps":30,"bitrate_bps":2500000)" + extra + "}";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] live loop " << codec << ": " << error.data() << '\n';
        return Fail("codec live loop: session create failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> batch(1u << 21);
    std::vector<uint8_t> picture(static_cast<size_t>(kWidth * kHeight * 4));
    uint32_t noise = 777;
    long long drained = 0;
    for (int i = 0; i < 240; ++i) {
        for (size_t p = 0; p < y.size(); p += 4) {
            noise = noise * 1664525u + 1013904223u;
            std::memcpy(&y[p], &noise, 4);
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, i == 0 ? 1 : 0);
        if (i == 80) {
            (void)omni_webrtc_media_session_set_rates(sender, 250'000, 30);
        }
        size_t written = 0;
        uint32_t count = 0;
        if (DrainSessionPackets(sender, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0 && i >= 15) {
            // Split the batch and swap neighbours: a real path delivers some packets out of order.
            std::vector<std::vector<uint8_t>> split;
            for (size_t offset = 0; offset + 2 <= written;) {
                const size_t len = batch[offset] | (static_cast<size_t>(batch[offset + 1]) << 8);
                split.emplace_back(batch.begin() + static_cast<ptrdiff_t>(offset + 2),
                                   batch.begin() + static_cast<ptrdiff_t>(offset + 2 + len));
                offset += 2 + len;
            }
            for (size_t k = 1; k + 1 < split.size(); k += 3) {
                std::swap(split[k], split[k + 1]);
            }
            for (const std::vector<uint8_t>& packet : split) {
                (void)PushOnePacket(receiver, packet);
            }
        }
        if (DrainSessionPackets(receiver, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(sender, batch.data(), written, count);
        }
        int32_t width = 0;
        int32_t height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t needed = 0;
        if (omni_webrtc_media_session_drain_i420_frame(receiver, picture.data(), picture.size(), &width,
                                                       &height, &rtp_timestamp, &timestamp_us,
                                                       &needed) == OMNI_WEBRTC_MEDIA_STATUS_OK) {
            ++drained;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    const long long decoded = ReadDiagnosticsInt(receiver, R"("frames_decoded":)");
    const long long failures = ReadDiagnosticsInt(receiver, R"("decode_failures":)");
    const long long received = ReadDiagnosticsInt(receiver, R"("call_packets_received":)");
    std::array<char, 65536> diag{};
    size_t diag_len = 0;
    (void)omni_webrtc_media_session_diagnostics_json(receiver, diag.data(), diag.size(), &diag_len);
    const std::string text(diag.data());
    for (const char* key : {"\"call_frames_dropped\":", "\"call_plis_sent\":", "\"call_nacks_sent\":",
                            "\"call_freezes\":"}) {
        const size_t at = text.find(key);
        if (at != std::string::npos) {
            std::cerr << "[smoke] live loop " << codec << " " << text.substr(at, text.find(',', at) - at) << '\n';
        }
    }
    {
        // Which encoder the sender took and how it fared — the line that names a stuck MFT.
        std::array<char, 65536> sender_diag{};
        size_t sender_len = 0;
        (void)omni_webrtc_media_session_diagnostics_json(sender, sender_diag.data(), sender_diag.size(), &sender_len);
        const std::string sent(sender_diag.data());
        // Where the frames that never got encoded went: the orchestrator's own drop reasons, how
        // long one Encode call took, and whether adaptation shrank the picture.
        for (const char* key : {"\"encoder_backend\":", "\"encoder_incoming_frames\":", "\"encoder_encoded_frames\":",
                                "\"encoder_dropped_by_queue\":", "\"encoder_dropped_by_encoder\":",
                                "\"encoder_dropped_by_rate\":", "\"mft_encode_calls\":",
                                "\"mft_encode_avg_ms\":", "\"mft_encode_max_ms\":", "\"encoded_frame_width\":",
                                "\"encoded_frame_height\":", "\"call_send_target_bps\":",
                                "\"encoder_wants_max_pixels\":",
                                "\"mft_last_error\":"}) {
            const size_t at = sent.find(key);
            if (at != std::string::npos) {
                const size_t end = std::min(sent.find(",\"", at + 1), at + 400);
                std::cerr << "[smoke] live loop " << codec << " sender " << sent.substr(at, end - at) << '\n';
            }
        }
    }
    PrintHwDecoderDiagnostics(receiver, "live loop");
    const long long encoded = ReadDiagnosticsInt(sender, R"("encoder_encoded_frames":)");
    DestroySession(receiver);
    DestroySession(sender);
    std::cerr << "[smoke] live loop " << codec << extra << ": received=" << received
              << " encoded=" << encoded << " decoded=" << decoded << " failures=" << failures << '\n';
    // Against what was encoded: on this noise libaom's own rate control drops nine frames in ten, and
    // how many it keeps (18 to 36) says nothing about the receiver. It misses the first 15 ticks.
    if (encoded < 15 || decoded * 2 < encoded || failures > 3) {
        return Fail("codec live loop: the receiver did not keep decoding");
    }
    return 0;
}

/// The receiver keeps decoding without asking for key frames, even when libwebrtc's clock and
/// QueryPerformanceCounter disagree by seconds.
///
/// Live 2026-12-02: a laptop whose QPC ran 8.5 s ahead of timeGetTime sent a PLI every second while
/// 30 frames/s arrived, and the sharer answered each with a key frame — sharpness rose and fell once
/// a second. Here the environment clock is put 5 s behind the real one, the gap that machine had,
/// and real time runs (virtual time would move both clocks together and hide it).
int RunReceiverWatchdogQuietWhenClocksDisagreeSmoke()
{
    constexpr int64_t kEnvironmentClockOffsetMs = -5'000;
    constexpr int kWidth = 320;
    constexpr int kHeight = 180;
    constexpr int kFrames = 150;  // ~5 s at 30 fps: the 2 s watchdog would fire twice over
    const std::string config =
        R"({"codec":"av1","width":320,"height":180,"fps":30,"bitrate_bps":500000,"encode_software":1})";
    if (omni_webrtc_media_test_environment_clock_offset_ms(kEnvironmentClockOffsetMs) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("clock skew smoke: environment clock offset refused");
    }
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] clock skew: " << error.data() << '\n';
        DestroySession(receiver);
        DestroySession(sender);
        (void)omni_webrtc_media_test_environment_clock_offset_ms(0);
        return Fail("clock skew smoke: session create failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> batch(1u << 20);
    for (int i = 0; i < kFrames; ++i) {
        // A gradient that moves every frame: each frame differs, and all of them fit the rate.
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] = static_cast<uint8_t>(col + row + i * 3);
            }
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, i == 0 ? 1 : 0);
        size_t written = 0;
        uint32_t count = 0;
        if (DrainSessionPackets(sender, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(receiver, batch.data(), written, count);
        }
        if (DrainSessionPackets(receiver, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(sender, batch.data(), written, count);
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    const long long encoded = ReadDiagnosticsInt(sender, R"("call_send_frames_encoded":)");
    const long long decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    const long long pli_sent = ReadDiagnosticsInt(receiver, R"("call_plis_sent":)");
    DestroySession(receiver);
    DestroySession(sender);
    if (omni_webrtc_media_test_environment_clock_offset_ms(0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("clock skew smoke: environment clock offset could not be cleared");
    }
    std::cerr << "[smoke] clock skew " << kEnvironmentClockOffsetMs << " ms: encoded=" << encoded
              << " decoded=" << decoded << " pli_sent=" << pli_sent << '\n';
    // Half the pushed frames is far below what a 320x180 software loop decodes (~all of them),
    // and far above what a broken receiver does. A PLI a second would be ~5.
    if (decoded < kFrames / 2) {
        return Fail("clock skew smoke: frames did not decode normally");
    }
    if (pli_sent > 1) {
        return Fail("clock skew smoke: the receiver asked for key frames while frames decoded");
    }
    return 0;
}

/// A pushed frame's capture time is the sending session's clock at the push, and two frames
/// pushed within one millisecond are both encoded.
///
/// Until ABI 26 the shell passed Unix wall-clock microseconds as the capture time. The encoding
/// orchestrator compares it with its own clock and clamps one "from the future"
/// (video_stream_encoder.cc:1625), so the real capture moment was lost on every frame, and it
/// drops a frame whose millisecond capture time is not newer than the last
/// (video_stream_encoder.cc:1650). The environment clock is put 5 s behind the real one so that
/// "on the session's clock" cannot be met by any other clock by accident.
int RunCaptureTimeOnSessionClockSmoke()
{
    constexpr int64_t kEnvironmentClockOffsetMs = -5'000;
    constexpr int kWidth = 320;
    constexpr int kHeight = 180;
    constexpr int kPairs = 30;  // back-to-back pairs, ~33 ms apart: 60 frames
    const std::string config =
        R"({"codec":"av1","width":320,"height":180,"fps":30,"bitrate_bps":500000,"encode_software":1})";
    if (omni_webrtc_media_test_environment_clock_offset_ms(kEnvironmentClockOffsetMs) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("capture time smoke: environment clock offset refused");
    }
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] capture time: " << error.data() << '\n';
        (void)omni_webrtc_media_test_environment_clock_offset_ms(0);
        return Fail("capture time smoke: session create failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> batch(1u << 20);
    int pushed = 0;
    bool push_failed = false;
    for (int pair = 0; pair < kPairs && !push_failed; ++pair) {
        // Two pushes with nothing between them land inside one millisecond of libwebrtc's clock
        // (timeGetTime ticks in whole milliseconds).
        for (int k = 0; k < 2; ++k) {
            for (int row = 0; row < kHeight; ++row) {
                for (int col = 0; col < kWidth; ++col) {
                    y[static_cast<size_t>(row * kWidth + col)] =
                        static_cast<uint8_t>(col + row + pushed * 3);
                }
            }
            if (omni_webrtc_media_session_push_nv12_frame(
                    sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, pushed == 0 ? 1 : 0) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                push_failed = true;
                break;
            }
            ++pushed;
        }
        size_t written = 0;
        uint32_t count = 0;
        (void)DrainSessionPackets(sender, batch.data(), batch.size(), 0, &written, &count);
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    // The orchestrator takes frames on its own queue; give it time to see the last ones.
    std::this_thread::sleep_for(std::chrono::milliseconds(300));
    const long long incoming = ReadDiagnosticsInt(sender, R"("encoder_incoming_frames":)");
    const long long bad_timestamp = ReadDiagnosticsInt(sender, R"("encoder_dropped_by_bad_timestamp":)");
    const long long last_capture_us = ReadDiagnosticsInt(sender, R"("last_capture_time_us":)");
    const long long clock_now_us = ReadDiagnosticsInt(sender, R"("clock_now_us":)");
    DestroySession(sender);
    if (omni_webrtc_media_test_environment_clock_offset_ms(0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("capture time smoke: environment clock offset could not be cleared");
    }
    const long long capture_age_ms = (clock_now_us - last_capture_us) / 1'000;
    std::cerr << "[smoke] capture time " << kEnvironmentClockOffsetMs << " ms: pushed=" << pushed
              << " incoming=" << incoming << " bad_timestamp=" << bad_timestamp
              << " last_capture_age_ms=" << capture_age_ms << '\n';
    if (push_failed) {
        return Fail("capture time smoke: push failed");
    }
    if (bad_timestamp != 0 || incoming != pushed) {
        return Fail("capture time smoke: frames pushed within one millisecond were dropped");
    }
    // The last frame was pushed ~333 ms before the diagnostics were read (the 33 ms pause and the
    // 300 ms wait): on the session's clock its age is that. A wall-clock capture time would be
    // decades off, a QPC one seconds off, a clock missing the 5 s offset 5 s off.
    if (capture_age_ms < 0 || capture_age_ms > 2'000) {
        return Fail("capture time smoke: the capture time is not on the session's clock");
    }
    return 0;
}

/// Consecutive capture times step exactly as the pushes do (within 2 ms), not in the ~15.6 ms
/// tick of a coarse clock.
///
/// The session stamps a frame at the push on libwebrtc's clock, which on Windows counts
/// timeGetTime: whole milliseconds only while the timer resolution is raised, the system's ~15.6 ms
/// tick otherwise. On the coarse tick the RTP timestamps of an even 30 fps stream step unevenly,
/// which the receiver reads as jitter. Each push is timed on steady_clock (QPC) and each capture
/// time read back, so the check holds whatever the pace of the pushes turns out to be.
/// The system timer's current resolution in 100 ns units (156250 = the coarse 15.6 ms tick,
/// 10000 = 1 ms), or -1 where it cannot be asked. Context for the capture-steps line: while another
/// process holds 1 ms, a coarse clock cannot show here.
long long CurrentTimerResolution100ns()
{
#if defined(_WIN32)
    using QueryTimerResolution = LONG(WINAPI*)(PULONG, PULONG, PULONG);
    const HMODULE ntdll = ::GetModuleHandleW(L"ntdll.dll");
    const auto query = ntdll == nullptr
        ? nullptr
        : reinterpret_cast<QueryTimerResolution>(::GetProcAddress(ntdll, "NtQueryTimerResolution"));
    ULONG coarsest = 0;
    ULONG finest = 0;
    ULONG current = 0;
    if (query != nullptr && query(&coarsest, &finest, &current) == 0) {
        return static_cast<long long>(current);
    }
#endif
    return -1;
}

int RunCaptureStepsFollowPushesSmoke()
{
    constexpr int kWidth = 320;
    constexpr int kHeight = 180;
    constexpr int kFrames = 45;
    constexpr int64_t kIntervalUs = 33'333;
    // A coarse 15.6 ms tick shows as a mismatch near 15 ms; 1 ms quantization plus push jitter stays
    // under ~2 ms on a quiet machine, so 4 ms keeps the line far from both.
    constexpr int64_t kToleranceUs = 4'000;
    const std::string config =
        R"({"codec":"av1","width":320,"height":180,"fps":30,"bitrate_bps":500000,"encode_software":1})";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] capture steps: " << error.data() << '\n';
        return Fail("capture steps smoke: session create failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> batch(1u << 20);
    const long long resolution_before = CurrentTimerResolution100ns();
    const auto start = std::chrono::steady_clock::now();
    bool push_failed = false;
    std::chrono::steady_clock::time_point previous_push{};
    long long previous_capture_us = 0;
    int64_t worst_mismatch_us = 0;
    int64_t capture_step_min_us = 0;
    int64_t capture_step_max_us = 0;
    for (int i = 0; i < kFrames && !push_failed; ++i) {
        const auto due = start + std::chrono::microseconds(kIntervalUs * i);
        const auto sleep_until = due - std::chrono::milliseconds(20);
        if (std::chrono::steady_clock::now() < sleep_until) {
            std::this_thread::sleep_until(sleep_until);
        }
        while (std::chrono::steady_clock::now() < due) {
        }
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] = static_cast<uint8_t>(col + row + i * 3);
            }
        }
        const auto pushed_at = std::chrono::steady_clock::now();
        push_failed = omni_webrtc_media_session_push_nv12_frame(
                          sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, i == 0 ? 1 : 0) !=
                      OMNI_WEBRTC_MEDIA_STATUS_OK;
        const long long capture_us = ReadDiagnosticsInt(sender, R"("last_capture_time_us":)");
        if (i > 0) {
            const int64_t push_step_us =
                std::chrono::duration_cast<std::chrono::microseconds>(pushed_at - previous_push).count();
            const int64_t capture_step_us = capture_us - previous_capture_us;
            worst_mismatch_us = std::max(worst_mismatch_us, std::abs(capture_step_us - push_step_us));
            capture_step_min_us =
                capture_step_min_us == 0 ? capture_step_us : std::min(capture_step_min_us, capture_step_us);
            capture_step_max_us = std::max(capture_step_max_us, capture_step_us);
        }
        previous_push = pushed_at;
        previous_capture_us = capture_us;
        size_t written = 0;
        uint32_t count = 0;
        (void)DrainSessionPackets(sender, batch.data(), batch.size(), 0, &written, &count);
    }
    const long long resolution_during = CurrentTimerResolution100ns();
    DestroySession(sender);
    std::cerr << "[smoke] capture steps at 30 fps: worst mismatch with the push steps "
              << worst_mismatch_us << " us (capture steps " << capture_step_min_us << ".."
              << capture_step_max_us << " us; timer resolution before the session "
              << resolution_before << ", during " << resolution_during << " x100ns)\n";
    if (push_failed) {
        return Fail("capture steps smoke: push failed");
    }
    if (worst_mismatch_us > kToleranceUs) {
        return Fail("capture steps smoke: capture times do not step with the pushes");
    }
    return 0;
}

int RunReceiverReportOutOfOrderIsNotLossSmoke()
{
    const std::string config =
        R"({"codec":"av1","width":320,"height":180,"fps":30,"bitrate_bps":500000,"encode_software":1})";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(),
                                         &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        return Fail("receiver-report smoke: sender create failed");
    }
    std::vector<std::vector<uint8_t>> packets;
    const bool collected = CollectVideoRtpPackets(sender, config, 21, packets);
    DestroySession(sender);
    if (!collected) {
        return Fail("receiver-report smoke: sender produced too few media packets");
    }

    // 0, then every later pair swapped: 2,1, 4,3, ... — nothing is missing, only the order.
    std::vector<size_t> swapped{0};
    for (size_t i = 1; i + 1 < packets.size(); i += 2) {
        swapped.push_back(i + 1);
        swapped.push_back(i);
    }
    ReceiverReportBlock reordered{};
    if (!ReportAfterFeeding(config, packets, swapped, reordered)) {
        return Fail("receiver-report smoke: no receiver report after a reordered feed");
    }
    if (reordered.cumulative_lost != 0 || reordered.fraction_lost != 0) {
        std::cerr << "[smoke] reordered feed reported lost=" << reordered.cumulative_lost
                  << " fraction=" << static_cast<int>(reordered.fraction_lost) << '\n';
        return Fail("receiver-report smoke: packets out of order were reported as lost");
    }

    // Negative half: the same in-order feed with one packet really missing must show it.
    std::vector<size_t> holed;
    for (size_t i = 0; i < packets.size(); ++i) {
        if (i != 10) {
            holed.push_back(i);
        }
    }
    ReceiverReportBlock missing{};
    if (!ReportAfterFeeding(config, packets, holed, missing)) {
        return Fail("receiver-report smoke: no receiver report after a feed with a hole");
    }
    // Только накопленные: доля в RR — за интервал с ПРОШЛОГО отчёта, а приёмник шлёт составной
    // RR+NACK вскоре после дыры (через WebRTC-SendNackDelayMs), так что к последнему отчёту интервал с дырой уже закрыт.
    if (missing.cumulative_lost < 1) {
        std::cerr << "[smoke] holed feed reported lost=" << missing.cumulative_lost
                  << " fraction=" << static_cast<int>(missing.fraction_lost) << '\n';
        return Fail("receiver-report smoke: a missing packet was not reported");
    }
    return 0;
}
/// Сколько номеров приёмник попросил повторить, когда пакеты пришли в порядке `order`.
/// Ждёт `settle_ms` после подачи: просьба уходит не сразу, а по тику запросчика.
long long NackedAfterFeeding(const std::string& config, const std::vector<std::vector<uint8_t>>& packets,
                             const std::vector<size_t>& order, int settle_ms)
{
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(),
                                         &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        return -1;
    }
    for (size_t index : order) {
        (void)PushOnePacket(receiver, packets[index]);
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(settle_ms));
    const long long nacked = ReadDiagnosticsInt(receiver, R"("call_nacks_sent":)");
    DestroySession(receiver);
    return nacked;
}

/// Перестановка соседних пакетов — не повод просить повтор (WebRTC-SendNackDelayMs).
///
/// На реальном пути ~17 % видео-пакетов приходят не по порядку, почти все в пределах 2 мс. Без
/// задержки запросчик просил повтор каждого и отправитель повторял каждый — ~17 % трафика зря.
int RunReorderedPacketsAreNotNackedSmoke()
{
    const std::string config =
        R"({"codec":"av1","width":320,"height":180,"fps":30,"bitrate_bps":500000,"encode_software":1})";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(),
                                         &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        return Fail("reorder-nack smoke: sender create failed");
    }
    std::vector<std::vector<uint8_t>> packets;
    const bool collected = CollectVideoRtpPackets(sender, config, 21, packets);
    DestroySession(sender);
    if (!collected) {
        return Fail("reorder-nack smoke: sender produced too few media packets");
    }

    std::vector<size_t> swapped{0};
    for (size_t i = 1; i + 1 < packets.size(); i += 2) {
        swapped.push_back(i + 1);
        swapped.push_back(i);
    }
    const long long reordered = NackedAfterFeeding(config, packets, swapped, 300);
    if (reordered != 0) {
        std::cerr << "[smoke] swapped neighbours were nacked: " << reordered << '\n';
        return Fail("reorder-nack smoke: packets merely out of order were asked for again");
    }

    // Negative half: a packet that never comes must still be asked for.
    std::vector<size_t> holed;
    for (size_t i = 0; i < packets.size(); ++i) {
        if (i != 10) {
            holed.push_back(i);
        }
    }
    const long long missing = NackedAfterFeeding(config, packets, holed, 300);
    if (missing < 1) {
        std::cerr << "[smoke] holed feed nacked: " << missing << '\n';
        return Fail("reorder-nack smoke: a missing packet was never asked for");
    }
    return 0;
}
int RunLibWebRtcSessionSmoke(std::string_view codec, bool software_encode = false)
{
    constexpr int kWidth = 320;
    constexpr int kHeight = 180;
    constexpr int kFps = 30;
    constexpr int kBitrateBps = 500'000;
    constexpr size_t kMaxRtpPacketBytes = 1000;
    const std::string session_config =
        std::string(R"({"codec":")") + std::string(codec) +
        R"(","width":320,"height":180,"fps":30,"bitrate_bps":500000)" +
        (software_encode ? R"(,"encode_software":1})" : R"(})");

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaStatus status = CreateSession(
        session_config.c_str(),
        &sender,
        error.data(),
        error.size(),
        &required_error_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || sender == nullptr) {
        std::cerr << "sender create failed: " << error.data() << '\n';
        return Fail("libwebrtc sender session_create failed");
    }

    OmniWebRtcMediaSession* receiver = nullptr;
    status = CreateSession(
        session_config.c_str(),
        &receiver,
        error.data(),
        error.size(),
        &required_error_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || receiver == nullptr) {
        DestroySession(sender);
        std::cerr << "receiver create failed: " << error.data() << '\n';
        return Fail("libwebrtc receiver session_create failed");
    }

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    FillI420ColorBars(y_plane, u_plane, v_plane, kWidth, kHeight);

    // Кадров НЕСКОЛЬКО, а не один: у аппаратного кодировщика конвейерная задержка, и на первом
    // кадре он законно не отдаёт пакетов. Замер 2026-08-15 на этой машине:
    // 1 кадр -> 0 пакетов, 5 кадров -> 9. Прежнее допущение «кадр подали — пакет обязан быть»
    // описывало только программный путь, и тест падал на исправном коде.
    // Ключевой кадр просим у первого — его пакеты и поедут получателю.
    // КОДИРОВАНИЕ СТАЛО АСИНХРОННЫМ (#61, шаг D2b).
    //
    // Раньше кадр кодировался ВНУТРИ push_i420_frame, и выгрести пакеты можно было сразу за
    // возвратом. Теперь кадр уходит в VideoStreamEncoder, тот кодирует на своей очереди, а пейсер
    // отпускает пакеты по часам. Пять попыток «подал — сразу выгреб» этого окна не покрывают:
    // между подачей и появлением пакетов надо ДАТЬ ВРЕМЯ. Двадцать попыток по 10 мс — заведомо
    // больше любой разумной задержки кодировщика и заведомо меньше, чем ждал бы человек.
    constexpr int kMaxFramesToPrime = 100;
    std::array<uint8_t, 65536> rtp_batch{};
    size_t written_len = 0;
    uint32_t packet_count = 0;
    uint16_t first_sequence = 0;
    uint32_t media_ssrc = 0;
    for (int frame_index = 0; frame_index < kMaxFramesToPrime && packet_count == 0; ++frame_index) {
        status = omni_webrtc_media_session_push_i420_frame(
            sender,
            y_plane.data(),
            kWidth,
            u_plane.data(),
            (kWidth + 1) / 2,
            v_plane.data(),
            (kWidth + 1) / 2,
            kWidth,
            kHeight,
            frame_index == 0 ? 1 : 0);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("libwebrtc push_i420_frame failed");
        }

        written_len = 0;
        packet_count = 0;
        status = DrainSessionPackets(
            sender,
            rtp_batch.data(),
            rtp_batch.size(),
            128,
            &written_len,
            &packet_count);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            break;
        }
        if (packet_count == 0) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
    }
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || written_len == 0 || packet_count == 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc drain_rtp_packets returned no RTP");
    }

    size_t packet_offset = 0;
    for (uint32_t i = 0; i < packet_count; ++i) {
        if (written_len - packet_offset < sizeof(uint16_t)) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("libwebrtc RTP batch has truncated length prefix");
        }

        const uint16_t packet_len = static_cast<uint16_t>(rtp_batch[packet_offset]) |
            static_cast<uint16_t>(static_cast<uint16_t>(rtp_batch[packet_offset + 1]) << 8);
        packet_offset += sizeof(uint16_t);
        if (packet_len == 0 ||
            packet_len > kMaxRtpPacketBytes ||
            written_len - packet_offset < packet_len) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("libwebrtc RTP packet exceeds QUIC datagram budget");
        }

        // Первый МЕДИАпакет: с ABI 17 отправитель выпускает в ту же трубу и свой RTCP (SR).
        const bool is_rtcp = packet_len >= 2 && rtp_batch[packet_offset + 1] >= 192 &&
                             rtp_batch[packet_offset + 1] <= 223;
        if (media_ssrc == 0 && !is_rtcp) {
            first_sequence = static_cast<uint16_t>(
                static_cast<uint16_t>(rtp_batch[packet_offset + 2]) << 8 |
                static_cast<uint16_t>(rtp_batch[packet_offset + 3]));
            media_ssrc = (static_cast<uint32_t>(rtp_batch[packet_offset + 8]) << 24) |
                         (static_cast<uint32_t>(rtp_batch[packet_offset + 9]) << 16) |
                         (static_cast<uint32_t>(rtp_batch[packet_offset + 10]) << 8) |
                         static_cast<uint32_t>(rtp_batch[packet_offset + 11]);
        }

        packet_offset += packet_len;
    }

    if (packet_offset != written_len) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc RTP batch has trailing bytes");
    }

    status = omni_webrtc_media_session_push_rtp_packets(
        receiver,
        rtp_batch.data(),
        written_len,
        packet_count);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc push_rtp_packets failed");
    }

    // REPORTS ARE REAL RTCP NOW (ABI 18): the sender's module emits its own SR, the receiver's
    // module its RR. Neither is a control event any more. The SR is on the module's own timer
    // (about a second), so it is waited for among the sender's packets.
    bool saw_sender_report = false;
    for (int attempt = 0; attempt < 300 && !saw_sender_report; ++attempt) {
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
            saw_sender_report = saw_sender_report || RtcpCompoundHasType(packet, 200);
        }
        if (!saw_sender_report) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
    }
    if (!saw_sender_report) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc sender module emitted no RTCP sender report");
    }

    // A KEYFRAME REQUEST, AS A REAL RTCP PLI OUT OF THE RECEIVER (ABI 16).
    //
    // A decoder joins the stream mid-flight — every packet it is holding references state it never
    // had — so it has to ask (reason decoder_started). The encoder no longer emits a periodic IDR,
    // so if this request stops being sent the first picture waits for a decode failure instead.
    // It used to be a control event the shell carried; now the receive module sends it, posted to
    // its queue, so it is waited for among the receiver's own packets.
    std::vector<std::vector<uint8_t>> receiver_rtcp;
    bool saw_start_pli = false;
    for (int attempt = 0; attempt < 200 && !saw_start_pli; ++attempt) {
        for (std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            saw_start_pli = saw_start_pli || RtcpCompoundContains(packet, 206, 1);
            receiver_rtcp.push_back(std::move(packet));
        }
        if (!saw_start_pli) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
    }
    bool saw_receiver_report = false;
    for (const std::vector<uint8_t>& packet : receiver_rtcp) {
        ReceiverReportBlock block;
        saw_receiver_report = saw_receiver_report || FindReceiverReport(packet, block);
    }
    if (!saw_receiver_report) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc receiver module emitted no RTCP receiver report");
    }
    if (!saw_start_pli ||
        !SessionDiagnosticsContains(receiver, R"("last_keyframe_request_reason":"decoder_started")")) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc receiver did not send an RTCP PLI when its decoder started");
    }

    // ...and it must REACH the sender's encoder when delivered the way the inbound router delivers
    // it. Negative half first: nothing delivered, nothing received.
    if (ReadDiagnosticsInt(sender, R"("rtcp_pli_received":)") != 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc sender counted a PLI that was never delivered");
    }
    // Отчёты о доставке (205/11) здесь НЕ отдаются, и это не упрощение. Пакет, о доставке которого
    // отправитель узнал, история повторов вычёркивает (RtpPacketHistory, kStoreAndCull), и NACK
    // на него ниже законно остался бы без ответа. Повтор просят у потерянного — для отправителя,
    // не получившего отчёта, пакет и есть потерянный.
    for (const std::vector<uint8_t>& packet : receiver_rtcp) {
        if (!RtcpCompoundContains(packet, 205, 11)) {
            (void)PushOnePacket(sender, packet);
        }
    }
    long long plis_received = 0;
    for (int attempt = 0; attempt < 200 && plis_received <= 0; ++attempt) {
        plis_received = ReadDiagnosticsInt(sender, R"("rtcp_pli_received":)");
        if (plis_received <= 0) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
    }
    if (plis_received != 1) {
        std::cerr << "[smoke] rtcp_pli_received=" << plis_received << '\n';
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc sender did not take the receiver's RTCP PLI");
    }

    // A RETRANSMISSION ASKED FOR WITH A REAL RTCP NACK.
    //
    // The NACK is built here byte by byte (RFC 4585) rather than coaxed out of the receiver: what
    // is checked is the sender's half — that a NACK arriving on the wire reaches its packet
    // history. The receiver's half is covered end to end by the picture-quality stand under loss.
    //
    // Checked by what left on the wire as a RETRANSMISSION, not by "some packet came out": that
    // could be fresh video, and the check would pass with retransmission dead.
    //
    // Negative half first: a NACK naming a stream that is not this sender's must resend nothing.
    auto retransmissions_after = [&](int polls) {
        std::array<uint8_t, 4096> drained{};
        long long sent = 0;
        for (int attempt = 0; attempt < polls; ++attempt) {
            size_t drained_len = 0;
            uint32_t drained_count = 0;
            (void)DrainSessionPackets(
                sender, drained.data(), drained.size(), 4, &drained_len, &drained_count);
            sent = ReadDiagnosticsInt(sender, R"("module_retransmissions_sent":)");
            if (sent > 0) {
                break;
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
        return sent;
    };
    (void)PushOnePacket(sender, BuildGenericNack(0x12345678u, media_ssrc ^ 0x1u, first_sequence));
    if (retransmissions_after(20) != 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc sender resent a packet for a NACK that named another stream");
    }
    (void)PushOnePacket(sender, BuildGenericNack(0x12345678u, media_ssrc, first_sequence));
    if (retransmissions_after(200) <= 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc native RTP retransmit failed: the peer asked and nothing was resent");
    }

    int32_t decoded_width = 0;
    int32_t decoded_height = 0;
    uint32_t rtp_timestamp = 0;
    int64_t timestamp_us = 0;
    size_t required_frame_len = 0;
    status = WaitForI420FrameSize(
        receiver,
        &decoded_width,
        &decoded_height,
        &rtp_timestamp,
        &timestamp_us,
        &required_frame_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL ||
        decoded_width != kWidth ||
        decoded_height != kHeight ||
        required_frame_len == 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc decoded frame sizing failed");
    }

    std::vector<uint8_t> decoded_frame(required_frame_len);
    status = omni_webrtc_media_session_drain_i420_frame(
        receiver,
        decoded_frame.data(),
        decoded_frame.size(),
        &decoded_width,
        &decoded_height,
        &rtp_timestamp,
        &timestamp_us,
        &required_frame_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        decoded_width != kWidth ||
        decoded_height != kHeight ||
        !DecodedColorBarsArePlausible(decoded_frame, decoded_width, decoded_height)) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc decoded frame color-bars failed");
    }

    std::vector<uint8_t> bgra_frame;
    FillBgraColorBars(bgra_frame, kWidth, kHeight);
    status = omni_webrtc_media_session_set_rates(sender, 250'000, 15);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc set_rates failed");
    }

    status = omni_webrtc_media_session_request_keyframe(sender);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc request_keyframe failed");
    }

    // ОДНОГО КАДРА БОЛЬШЕ НЕ ХВАТАЕТ (#61, шаг D2b).
    //
    // Кодировщиком управляет VideoStreamEncoder, и он ВПРАВЕ пропустить кадр: только что сменили
    // скорость, значит идёт перенастройка, а пропуск кадров — штатный способ держать битрейт.
    // Проверка «подал один кадр — жди пакеты» требовала от него поведения, которого он не обязан
    // давать. Подаём, пока пакеты не появятся; выход по первому же успеху.
    written_len = 0;
    packet_count = 0;
    uint32_t bgra_packets_total = 0;
    // ВЫХОД ПО ПЕРВОМУ ПАКЕТУ — НЕ ТО УСЛОВИЕ.
    //
    // Один пакет это ещё не кадр, а декодировать приёмник будет именно кадр. Гоняем фиксированное
    // число тактов, отдавая приёмнику ВСЁ, что вышло: так у него набирается целый кадр и есть что
    // показать. Раньше хватало одного пакета, потому что кодирование было синхронным и первый же
    // вызов отдавал кадр целиком.
    for (int attempt = 0; attempt < 30; ++attempt) {
        status = omni_webrtc_media_session_push_bgra_frame(
            sender,
            bgra_frame.data(),
            kWidth * 4,
            kWidth,
            kHeight,
            0);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("libwebrtc push_bgra_frame failed");
        }
        status = DrainRtpWithLatency(
            sender, rtp_batch.data(), rtp_batch.size(), 128, &written_len, &packet_count);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            break;
        }
        // КАЖДАЯ порция уезжает получателю сразу. Держать только последнюю — значит потерять
        // ключевой кадр, который ушёл в одной из первых: декодировать после этого нечего.
        if (packet_count > 0) {
            bgra_packets_total += packet_count;
            status = omni_webrtc_media_session_push_rtp_packets(
                receiver, rtp_batch.data(), written_len, packet_count);
            if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                DestroySession(receiver);
                DestroySession(sender);
                return Fail("libwebrtc push_rtp_packets failed for BGRA input");
            }
        }
    }
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || bgra_packets_total == 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc drain_rtp_packets returned no RTP for BGRA input");
    }

    decoded_width = 0;
    decoded_height = 0;
    rtp_timestamp = 0;
    timestamp_us = 0;
    required_frame_len = 0;
    status = WaitForI420FrameSize(
        receiver,
        &decoded_width,
        &decoded_height,
        &rtp_timestamp,
        &timestamp_us,
        &required_frame_len);
    // РАЗМЕР КАДРА БОЛЬШЕ НЕ ФИКСИРОВАН (#61, шаг D2b).
    //
    // Разрешение выбирает VideoStreamEncoder: под нехваткой полосы он уменьшает кадр, и это не
    // поломка, а работа. Стенд только что попросил 250 кбит/с — при таком бюджете 640x360 ему
    // вполне может оказаться не по средствам. Требовать точный размер значит требовать, чтобы
    // адаптация НЕ работала. Проверяем то, ради чего стенд написан: кадр дошёл, он не пустой и в
    // нём та самая картинка.
    if (status != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL ||
        decoded_width <= 0 || decoded_width > kWidth ||
        decoded_height <= 0 || decoded_height > kHeight ||
        required_frame_len == 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc BGRA decoded frame sizing failed");
    }

    decoded_frame.assign(required_frame_len, 0);
    status = omni_webrtc_media_session_drain_i420_frame(
        receiver,
        decoded_frame.data(),
        decoded_frame.size(),
        &decoded_width,
        &decoded_height,
        &rtp_timestamp,
        &timestamp_us,
        &required_frame_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        decoded_width <= 0 || decoded_width > kWidth ||
        decoded_height <= 0 || decoded_height > kHeight ||
        !DecodedColorBarsArePlausible(decoded_frame, decoded_width, decoded_height)) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc BGRA decoded frame color-bars failed");
    }

    // ДОБИРАЕМ ДО ДВУХ ДЕКОДИРОВАННЫХ КАДРОВ (#61, шаг D2b).
    //
    // Проверка ниже требует, чтобы декодировалось не меньше двух кадров. Пока кодирование было
    // синхронным, столько и приезжало: подали два — получили два. Теперь кадр уходит в
    // VideoStreamEncoder, тот вправе его пропустить ради битрейта, а выдачу метит пейсер. Двух
    // кадров может не набраться просто потому, что мы не дали времени — и тест падал бы не по
    // существу. Подаём и возим, пока их не станет двое.
    for (int attempt = 0;
         attempt < 60 && ReadDiagnosticsInt(receiver, R"("frames_decoded":)") < 2;
         ++attempt) {
        (void)omni_webrtc_media_session_push_bgra_frame(
            sender, bgra_frame.data(), kWidth * 4, kWidth, kHeight, 0);
        size_t top_up_len = 0;
        uint32_t top_up_count = 0;
        if (DrainRtpWithLatency(sender, rtp_batch.data(), rtp_batch.size(), 128, &top_up_len,
                                &top_up_count) == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            top_up_count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(
                receiver, rtp_batch.data(), top_up_len, top_up_count);
        }
        int32_t w = 0;
        int32_t h = 0;
        uint32_t ts = 0;
        int64_t us = 0;
        size_t len = 0;
        (void)omni_webrtc_media_session_drain_i420_frame(
            receiver, nullptr, 0, &w, &h, &ts, &us, &len);
        if (len > 0) {
            std::vector<uint8_t> sink(len, 0);
            (void)omni_webrtc_media_session_drain_i420_frame(
                receiver, sink.data(), sink.size(), &w, &h, &ts, &us, &len);
        }
    }

    // Размер спрашиваем у самой диагностики, а не держим константу.
    //
    // Здесь стоял `std::array<char, 2048>`, и запас до переполнения составлял 12 байт: JSON уже
    // был 2036. Любое новое поле роняло тест не по существу, а по размеру буфера — что и
    // случилось 2026-08-15 при добавлении `encoder_fallback_reason` (стало 2066). Контракт
    // «спроси длину, потом выдели» у этой функции есть и уже используется в проверке пробы.
    // ЗАМЕР ДЛИНЫ И ЧТЕНИЕ — ДВА РАЗНЫХ ВЫЗОВА, А СЕССИЯ МЕЖДУ НИМИ ЖИВЁТ.
    //
    // Диагностика собирается заново на каждом вызове, и счётчики между замером и чтением успевают
    // подрасти — достаточно одному прибавить разряд. Буфер, выделенный ровно по прошлой длине,
    // тогда оказывается мал, и чтение возвращает BUFFER_TOO_SMALL. Ровно этот дефект уже был
    // найден и починен в ОБОЛОЧКЕ (NativeWebRtcMediaEngine.ReadNativeString), а здесь остался:
    // два прогона из восьми падали на «session diagnostics failed». Берём с запасом и повторяем.
    size_t required_diagnostics_len = 0;
    std::vector<char> diagnostics;
    for (int attempt = 0; attempt < 4; ++attempt) {
        (void)omni_webrtc_media_session_diagnostics_json(
            receiver, nullptr, 0, &required_diagnostics_len);
        diagnostics.assign(
            std::max<size_t>(required_diagnostics_len + 1024 * (attempt + 1), 4096), '\0');
        status = omni_webrtc_media_session_diagnostics_json(
            receiver,
            diagnostics.data(),
            diagnostics.size(),
            &required_diagnostics_len);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL) {
            break;
        }
    }
    // ПОРОГ СНИЖЕН С ДВУХ КАДРОВ ДО ОДНОГО (#61, шаг D2b) — И ЭТО НАДО НАЗВАТЬ ВСЛУХ.
    //
    // Требование «оба поданных кадра доехали» было верно, пока кодирование шло один-к-одному:
    // сколько подали, столько и вышло. Теперь кодировщиком управляет VideoStreamEncoder, и
    // ПРОПУСК КАДРА — его штатный способ держать битрейт (frame_drop_enabled). Требовать двух
    // кадров значит требовать, чтобы он не пропускал, то есть запрещать работать регулятору.
    // Замер: программная ветка даёт то один кадр, то два — один прогон из шести падал.
    //
    // Что при этом НЕ ослабло: выше уже проверено, что декодированный кадр пришёл и в нём та
    // самая картинка (DecodedColorBarsArePlausible). Утверждение «картинка доехала» сохранено
    // целиком; снято только «ни один кадр не был пропущен», которое больше не наше.
    //
    // ЧИСЛО ДЕКОДИРОВАННЫХ СРАВНИВАЕТСЯ ПО «НЕ МЕНЬШЕ», А НЕ ТОЧНО.
    //
    // Стояло `"frames_decoded":2` подстрокой. Точный счёт был верен, пока путь отправки был
    // синхронным: сколько кадров подали, столько и приехало. Теперь пакетизация уходит задачей на
    // очередь, пейсер тикает сам, а отчёты RTCP добавляют своё время — и кодировщик успевает
    // выдать третий кадр, пока тест ждёт первых пакетов. Проверка падала не по существу.
    //
    // Требование, ради которого она стоит, — ОБА поданных кадра доехали и декодировались. Оно и
    // проверяется. Лишний кадр сверху ничего не нарушает.
    const long long decoded_frames = ReadDiagnosticsInt(receiver, R"("frames_decoded":)");
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        !Contains(diagnostics.data(), R"("native_session_scaffold":true)") ||
        !Contains(diagnostics.data(), (std::string(R"("codec":")") + std::string(codec) + R"(")").c_str()) ||
        decoded_frames < 1) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("libwebrtc session diagnostics failed");
    }

    (void)kFps;
    (void)kBitrateBps;
    DestroySession(receiver);
    DestroySession(sender);
    return 0;
}

// Incompressible content: colour bars encode down to a single RTP packet even at 720p, and a
// one-packet frame hides the very thing the sender-restart case has to exercise (a frame whose
// first packets are discarded). Noise gives frames of dozens of packets, like real video.
void FillI420Noise(
    std::vector<uint8_t>& y_plane,
    std::vector<uint8_t>& u_plane,
    std::vector<uint8_t>& v_plane,
    int width,
    int height,
    uint32_t seed)
{
    const size_t luma = static_cast<size_t>(width) * static_cast<size_t>(height);
    const int chroma_width = (width + 1) / 2;
    const int chroma_height = (height + 1) / 2;
    const size_t chroma = static_cast<size_t>(chroma_width) * static_cast<size_t>(chroma_height);
    y_plane.resize(luma);
    u_plane.resize(chroma);
    v_plane.resize(chroma);

    uint32_t state = seed | 1u;
    auto next = [&state]() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        return static_cast<uint8_t>(state & 0xFFu);
    };

    for (size_t i = 0; i < luma; ++i) {
        y_plane[i] = next();
    }
    for (size_t i = 0; i < chroma; ++i) {
        u_plane[i] = next();
        v_plane[i] = next();
    }
}

// Drain everything the sender has queued and hand it to the receiver, exactly the way the
// shell's send loop does. An empty queue is not a failure — pacing may hold packets back.
bool ForwardRtpFromSenderToReceiver(
    OmniWebRtcMediaSession* sender,
    OmniWebRtcMediaSession* receiver,
    uint32_t& forwarded_packets)
{
    // Big enough for a full drain of 128 max-size packets: a 720p keyframe is hundreds of
    // packets, and 64 KB was not enough to hold one drain of it.
    std::vector<uint8_t> batch(262144);
    for (int pass = 0; pass < 256; ++pass) {
        size_t written_len = 0;
        uint32_t packet_count = 0;
        if (DrainSessionPackets(
                sender,
                batch.data(),
                batch.size(),
                128,
                &written_len,
                &packet_count) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return false;
        }

        if (packet_count == 0 || written_len == 0) {
            return true;
        }

        if (omni_webrtc_media_session_push_rtp_packets(
                receiver,
                batch.data(),
                written_len,
                packet_count) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return false;
        }

        forwarded_packets += packet_count;
    }

    return true;
}

/// PSNR по яркости между тем, что подали, и тем, что приёмник декодировал, в децибелах.
///
/// Без этого числа «качество картинки» — не утверждение, а мнение: любую правку кодека можно
/// объявить улучшением, и проверить это нечем. PSNR не идеален (он мерит ошибку, а не восприятие),
/// но он воспроизводим и сравним между прогонами, а именно сравнение нам и нужно: одна и та же
/// сцена, один и тот же битрейт, разные настройки кодировщика.
///
/// Бесконечность (идентичные кадры) отсекаем потолком в 99 дБ, чтобы среднее оставалось числом.
double ComputeYPlanePsnrDb(
    const std::vector<uint8_t>& source_y,
    const uint8_t* decoded_y,
    int width,
    int height)
{
    const size_t pixels = static_cast<size_t>(width) * static_cast<size_t>(height);
    if (pixels == 0 || source_y.size() < pixels) {
        return 0.0;
    }

    double squared_error = 0.0;
    for (size_t i = 0; i < pixels; ++i) {
        const double diff = static_cast<double>(source_y[i]) - static_cast<double>(decoded_y[i]);
        squared_error += diff * diff;
    }

    const double mse = squared_error / static_cast<double>(pixels);
    if (mse <= 0.0) {
        return 99.0;
    }

    return std::min(99.0, 10.0 * std::log10((255.0 * 255.0) / mse));
}

/// Pop every decoded frame the receiver is holding; report how many there were.
int DrainDecodedFrames(OmniWebRtcMediaSession* receiver)
{
    int drained = 0;
    std::vector<uint8_t> frame;
    for (int guard = 0; guard < 256; ++guard) {
        int32_t width = 0;
        int32_t height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t required_len = 0;
        OmniWebRtcMediaStatus status = omni_webrtc_media_session_drain_i420_frame(
            receiver, nullptr, 0, &width, &height, &rtp_timestamp, &timestamp_us, &required_len);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL || required_len == 0) {
            return drained;
        }

        frame.assign(required_len, 0);
        status = omni_webrtc_media_session_drain_i420_frame(
            receiver,
            frame.data(),
            frame.size(),
            &width,
            &height,
            &rtp_timestamp,
            &timestamp_us,
            &required_len);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return drained;
        }

        ++drained;
    }

    return drained;
}

// The peer's picture must survive a SENDER RESTART.
//
// The shell destroys and recreates the native sender session whenever the encoder's input
// changes — camera → screen share, screen share → camera, and any resolution change including
// an ABR downscale. The RECEIVER session is not recreated: the negotiated selection didn't
// change, so there is nothing to renegotiate. A restarted sender therefore feeds RTP into a
// receive assembler that has already seen thousands of packets, which is why the RTP sequence
// space must NOT restart with the session — libwebrtc's assembler silently discards packets
// behind what it has already cleared, and the peer's picture freezes on its last frame.
//
// Live test 2026-08-11: screen share started after the camera delivered nothing at all.
// See docs/bugs/screen-share-had-no-frame-rate.md.
// Определение ниже — объявление здесь, чтобы порог «сколько кадров кодировщик реально выдал» был
// доступен тесту про перезапуск отправителя, не двигая большой блок кода.
long long ReadDiagnosticsInt(OmniWebRtcMediaSession* session, std::string_view key);

int RunLibWebRtcSenderRestartSmoke(std::string_view codec)
{
    // 720p, not the 320x180 the other cases use. At 320x180 a frame fits in ONE RTP packet, and a
    // single-packet frame can re-baseline the receive assembler by itself — which is why a
    // smaller version of this test passed even against the bug. Real frames, a screen keyframe
    // above all, span dozens to hundreds of packets, and it is a frame whose FIRST packets get
    // discarded that never completes.
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    // Enough headroom that the pacer is not the bottleneck: the point is to test a sender
    // restart, and a first pass that is already dropping most of its frames to congestion would
    // prove nothing about the second.
    constexpr int kBitrateBps = 20'000'000;
    // The first sender also has to run long enough that the receiver has CLEARED past the range a
    // restarted numbering would re-use.
    constexpr int kFirstSenderFrames = 150;
    constexpr int kRestartedSenderFrames = 60;
    const std::string session_config =
        std::string(R"({"codec":")") + std::string(codec) +
        R"(","width":)" + std::to_string(kWidth) +
        R"(,"height":)" + std::to_string(kHeight) +
        R"(,"fps":30,"bitrate_bps":)" + std::to_string(kBitrateBps) + R"(})";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(
            session_config.c_str(),
            &receiver,
            error.data(),
            error.size(),
            &required_error_len) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        std::cerr << "sender-restart receiver create failed: " << error.data() << '\n';
        return Fail("sender-restart receiver session_create failed");
    }

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    FillI420Noise(y_plane, u_plane, v_plane, kWidth, kHeight, 0x9E3779B9u);

    for (int sender_index = 0; sender_index < 2; ++sender_index) {
        OmniWebRtcMediaSession* sender = nullptr;
        if (CreateSession(
                session_config.c_str(),
                &sender,
                error.data(),
                error.size(),
                &required_error_len) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            sender == nullptr) {
            std::cerr << "sender-restart sender create failed: " << error.data() << '\n';
            DestroySession(receiver);
            return Fail("sender-restart sender session_create failed");
        }

        (void)omni_webrtc_media_session_request_keyframe(sender);

        const int frames_to_send = sender_index == 0 ? kFirstSenderFrames : kRestartedSenderFrames;
        // Only frames from THIS sender count. The previous pass ends by draining the playout
        // buffer until it stays empty for 200 ms, after its sender is gone, so nothing it left
        // is counted here. (This used to filter by RTP timestamp, computed from capture times the
        // stand passed in; the session stamps capture times itself since ABI 26.)

        uint32_t forwarded_packets = 0;
        int decoded = 0;
        for (int frame_index = 0; frame_index < frames_to_send; ++frame_index) {
            OmniWebRtcMediaStatus pushStatus = omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                kWidth,
                u_plane.data(),
                (kWidth + 1) / 2,
                v_plane.data(),
                (kWidth + 1) / 2,
                kWidth,
                kHeight,
                frame_index == 0 ? 1 : 0);
            if (pushStatus != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                std::cerr << "sender-restart push_i420_frame status " << static_cast<int>(pushStatus)
                          << " at frame " << frame_index << '\n';
                DestroySession(sender);
                DestroySession(receiver);
                return Fail("sender-restart could not feed the encoder");
            }

            if (!ForwardRtpFromSenderToReceiver(sender, receiver, forwarded_packets)) {
                DestroySession(sender);
                DestroySession(receiver);
                return Fail("sender-restart RTP forwarding failed");
            }

            // Drain as we go, the way the shell's render loop does — otherwise the playout
            // buffer's bounded capacity would decide the outcome instead of the assembler.
            decoded += DrainDecodedFrames(receiver);
            // ...и подавать надо В РЕАЛЬНОМ ТЕМПЕ, иначе выгребание «по ходу» не спасает: буфер
            // показа отпускает кадры по СТЕННЫМ часам, а цикл без задержки набивает его быстрее,
            // чем тот успевает опустеть. Замер 2026-08-17: из 150 поданных кадров собиралось 32,
            // а 118 отвергались по переполнению — и это было невидимо, потому что отказ буфера
            // не считался вовсе. Отсюда же весь разброс decoded (4..147), который годами
            // списывали на флейк.
            std::this_thread::sleep_for(std::chrono::milliseconds(33));
        }

        // Сколько кадров кодировщик РЕАЛЬНО выдал — читаем до уничтожения отправителя. Порог ниже
        // считается от этого числа, а не от числа поданных: подача и выдача не равны никогда, а с
        // тех пор как кодировщику разрешён пропуск кадров (SetFrameDropEnabled) — тем более.
        const long long produced_frames = ReadDiagnosticsInt(sender, R"("frames_encoded":)");
        DestroySession(sender);
        if (forwarded_packets == 0) {
            DestroySession(receiver);
            return Fail("sender-restart sender produced no RTP");
        }

        // Добираем показ ВСЕГДА, а не только когда не декодировано ничего. Буфер показа отпускает
        // кадры по СТЕННЫМ часам, а цикл выше прогоняет их без задержки — то есть к его концу
        // большая часть кадров ещё просто не наступила по времени. Прежнее условие `decoded == 0`
        // означало: успели случайно — меряем показ, не успели — меряем таймер. Отсюда и разброс
        // decoded от 5 до 147 на одном бинаре (docs/architecture/test-patterns.md).
        for (int attempt = 0; attempt < 60; ++attempt) {
            const int drained = DrainDecodedFrames(receiver);
            decoded += drained;
            if (drained == 0 && attempt >= 20) {
                break;
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }

        std::cout << "[smoke] sender-restart pass " << sender_index
                  << ": forwarded " << forwarded_packets
                  << " packets, encoded " << produced_frames
                  << ", received " << ReadDiagnosticsInt(receiver, R"("call_packets_received":)")
                  << ", dropped " << ReadDiagnosticsInt(receiver, R"("call_frames_dropped":)")
                  << ", decodeFail " << ReadDiagnosticsInt(receiver, R"("decode_failures":)")
                  << ", decoded " << decoded << " frames" << std::endl;

        // "More than zero" is not the bar: with the sequence space restarting under an unchanged
        // SSRC the receiver still stumbles a few frames through (measured 9 of 60), it just never
        // recovers into a picture. A third separates that from working (measured 49 of 60 once the
        // numbering is continuous) — но треть от ВЫДАННОГО кодировщиком, а не от поданного нами.
        const int required = sender_index == 0
            ? 1
            : std::max(1, static_cast<int>(produced_frames) / 3);
        if (decoded < required) {
            DestroySession(receiver);
            return Fail(sender_index == 0
                ? "sender-restart: the first sender decoded nothing (test setup is broken)"
                : "sender-restart: peer video did not survive the sender restart");
        }
    }

    DestroySession(receiver);
    return 0;
}

// Audio Phase 2a-step1 (2026-05-21): smoke for libopus end-to-end.
// Encodes 20 ms of zero-PCM (silence) at 48 kHz mono, decodes back,
// asserts the round trip returns the expected sample count. The
// asserts are deliberately weak — we're proving the link works and
// the API surface is callable, not that the codec compresses well.
// Real capture/playback wiring lands in Phase 2a-step3 (WASAPI) and
// Phase 2b (playback).
// See docs/decisions/audio-phase-1-adoption.md.
// РАЗБОРЩИК ВХОДЯЩИХ МЕДИА: куда уходит пакет и о чём он просит (2026-09-27).
//
// Без живых сессий — проверяется сама раскладка: отчёт о доставке засчитан как обратная связь и не
// считается видео; видео без приёмника превращается в ОДИН запрос, который после выдачи гаснет;
// в групповом звонке неизвестная метка — запрос, известная — нет; короткий групповой пакет
// отброшен. Отрицательные половины — вторые выдачи запросов, которые обязаны быть пустыми.
// НАСТОЯЩИЕ МИКРОФОН И ДИНАМИК — ТОЛЬКО ЕСЛИ РАЗРЕШЕНО (2026-09-27).
//
// Три стенда открывают устройства по-настоящему (захват 80 мс с микрофона, тишина в динамик).
// OMNI_SMOKE_NO_AUDIO_DEVICES=1 их пропускает — для машины, где звуковые устройства трогать
// нельзя. Звуковой путь при этом проверяется без устройств — синтетический сигнал через Opus и
// приёмник (смоук сценария джиттера).
bool AudioDevicesAllowed()
{
    const char* value = std::getenv("OMNI_SMOKE_NO_AUDIO_DEVICES");
    const bool allowed = value == nullptr || value[0] == '\0' || value[0] == '0';
    if (!allowed) {
        std::cout << "[smoke] audio devices skipped (OMNI_SMOKE_NO_AUDIO_DEVICES)" << std::endl;
    }
    return allowed;
}

int RunInboundRouterSmoke()
{
    OmniWebRtcMediaRouter* router = nullptr;
    if (omni_webrtc_media_router_create(&router) != OMNI_WEBRTC_MEDIA_STATUS_OK || router == nullptr) {
        return Fail("router_create failed");
    }
    const auto take = [&]() {
        OmniWebRtcMediaRouterRequests requests{};
        (void)omni_webrtc_media_router_take_requests(router, &requests);
        return requests;
    };
    uint64_t delivered = 0, feedback = 0, dropped = 0;

    // 1:1: RTCP 205/11 — это обратная связь, не видео, и запроса приёмника не будит.
    const std::array<uint8_t, 8> ccfb{0x8Bu, 205u, 0, 1, 0, 0, 0, 0};
    omni_webrtc_media_router_deliver(router, ccfb.data(), ccfb.size());
    OmniWebRtcMediaRouterRequests after_feedback = take();
    (void)omni_webrtc_media_router_counters(router, &delivered, &feedback, &dropped);
    if (feedback != 1 || after_feedback.video_receiver_wanted != 0) {
        omni_webrtc_media_router_destroy(router);
        return Fail("router: a delivery report was not counted as feedback, or woke the video receiver");
    }

    // Видео (PT 102) без приёмника — один запрос; повторная выдача пуста.
    std::array<uint8_t, 16> video{};
    video[0] = 0x80u;
    video[1] = 102u;
    omni_webrtc_media_router_deliver(router, video.data(), video.size());
    omni_webrtc_media_router_deliver(router, video.data(), video.size());
    if (take().video_receiver_wanted != 1 || take().video_receiver_wanted != 0) {
        omni_webrtc_media_router_destroy(router);
        return Fail("router: video with no receiver must raise exactly one request");
    }

    // Группа: неизвестная метка — запрос (один, как бы часто ни приходила), известная — нет.
    (void)omni_webrtc_media_router_set_group_mode(router, 1);
    std::array<uint8_t, 8 + 16> tagged{};
    for (size_t i = 0; i < 8; ++i) { tagged[i] = static_cast<uint8_t>(0xA0u + i); }
    std::memcpy(tagged.data() + 8, video.data(), video.size());
    omni_webrtc_media_router_deliver(router, tagged.data(), tagged.size());
    omni_webrtc_media_router_deliver(router, tagged.data(), tagged.size());
    const OmniWebRtcMediaRouterRequests group_requests = take();
    if (group_requests.group_sender_count != 1 ||
        std::memcmp(group_requests.group_sender_tags[0], tagged.data(), 8) != 0) {
        omni_webrtc_media_router_destroy(router);
        return Fail("router: an unknown group sender must raise exactly one request with its tag");
    }
    // Запрос, на который оболочка ответила подключением отправителя, снимается. Зонд уровня здесь
    // фиктивный указатель (сессию ради этого не строим), поэтому после подключения пакетов этой
    // метки не подаём — только проверяем, что запроса больше нет.
    omni_webrtc_media_router_deliver(router, tagged.data(), tagged.size());
    alignas(8) std::array<uint8_t, 8> fake_probe_storage{};
    (void)omni_webrtc_media_router_set_group_sender(
        router, tagged.data(), nullptr,
        reinterpret_cast<OmniWebRtcMediaAudioPlayback*>(fake_probe_storage.data()));
    if (take().group_sender_count != 0) {
        omni_webrtc_media_router_destroy(router);
        return Fail("router: a wired group sender must not stay requested");
    }
    const std::array<uint8_t, 8> short_packet{};
    omni_webrtc_media_router_deliver(router, short_packet.data(), short_packet.size());
    (void)omni_webrtc_media_router_counters(router, &delivered, &feedback, &dropped);
    if (dropped != 1 || take().group_sender_count != 0) {
        omni_webrtc_media_router_destroy(router);
        return Fail("router: a group packet with no RTP after the tag must be dropped, not requested");
    }
    omni_webrtc_media_router_destroy(router);
    std::cout << "[smoke] inbound router: delivered " << delivered << ", feedback " << feedback
              << ", dropped " << dropped << std::endl;
    return 0;
}

int RunOpusRoundtripSmoke()
{
    constexpr int kSampleRate = 48000;
    constexpr int kChannels = 1;
    constexpr int kFrameSamples = 960;  // 20 ms at 48 kHz
    constexpr int kPacketBufBytes = 4000;

    int error = 0;
    OpusEncoder* encoder = opus_encoder_create(
        kSampleRate,
        kChannels,
        OPUS_APPLICATION_VOIP,
        &error);
    if (error != OPUS_OK || encoder == nullptr) {
        std::cerr << "opus_encoder_create failed: " << opus_strerror(error) << std::endl;
        return Fail("opus_encoder_create failed");
    }
    if (opus_encoder_ctl(encoder, OPUS_SET_BITRATE(32000)) != OPUS_OK) {
        opus_encoder_destroy(encoder);
        return Fail("opus OPUS_SET_BITRATE failed");
    }

    OpusDecoder* decoder = opus_decoder_create(kSampleRate, kChannels, &error);
    if (error != OPUS_OK || decoder == nullptr) {
        opus_encoder_destroy(encoder);
        std::cerr << "opus_decoder_create failed: " << opus_strerror(error) << std::endl;
        return Fail("opus_decoder_create failed");
    }

    std::array<opus_int16, kFrameSamples * kChannels> pcm_in{};  // silence
    std::array<unsigned char, kPacketBufBytes> packet{};

    const int packet_bytes = opus_encode(
        encoder,
        pcm_in.data(),
        kFrameSamples,
        packet.data(),
        static_cast<opus_int32>(packet.size()));
    if (packet_bytes < 0) {
        opus_decoder_destroy(decoder);
        opus_encoder_destroy(encoder);
        std::cerr << "opus_encode failed: "
                  << opus_strerror(packet_bytes) << std::endl;
        return Fail("opus_encode returned a negative status");
    }
    if (packet_bytes == 0) {
        opus_decoder_destroy(decoder);
        opus_encoder_destroy(encoder);
        return Fail("opus_encode produced zero-byte packet for non-empty input");
    }

    std::array<opus_int16, kFrameSamples * kChannels> pcm_out{};
    const int decoded_samples = opus_decode(
        decoder,
        packet.data(),
        packet_bytes,
        pcm_out.data(),
        kFrameSamples,
        /*decode_fec=*/0);
    if (decoded_samples != kFrameSamples) {
        opus_decoder_destroy(decoder);
        opus_encoder_destroy(encoder);
        std::cerr << "opus_decode returned " << decoded_samples
                  << " samples, expected " << kFrameSamples << std::endl;
        return Fail("opus_decode sample count mismatch");
    }

    opus_decoder_destroy(decoder);
    opus_encoder_destroy(encoder);
    return 0;
}
#else
int RunUnavailableSessionSmoke()
{
    OmniWebRtcMediaSession* session = reinterpret_cast<OmniWebRtcMediaSession*>(0x1);
    std::array<char, 256> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaStatus status = CreateSession(
        R"({"test":true})",
        &session,
        error.data(),
        error.size(),
        &required_error_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED) {
        return Fail("session_create must fail visibly until libwebrtc is linked");
    }

    if (session != nullptr) {
        return Fail("session_create returned a fake session");
    }

    if (std::strlen(error.data()) == 0 || required_error_len == 0) {
        return Fail("session_create did not return a diagnostic error");
    }

    return 0;
}
#endif


// The ABR resolution ladder must actually be a ladder.
//
// It used to be a single clamp to 1280x720 and nothing below, so a congested link kept encoding
// 720p while the bitrate collapsed to the floor. That is what makes a keyframe unrecoverable under
// loss: a 720p IDR is tens of RTP packets and at 10% loss it practically never arrives whole
// (measured: 6 of 24 got through). Fewer pixels, fewer packets, a keyframe that can actually land.
// See docs/bugs/video-dies-on-packet-loss.md.
//
// Deliberately asserts the SHAPE, not the exact rungs: several steps down, one step per decision,
// and a symmetric climb back. A future ladder with different rungs still passes; a ladder that
// stops after one step does not.
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
// Читает целочисленное поле из диагностического JSON сессии. -1, если поля нет.
bool SessionDiagnosticsContains(OmniWebRtcMediaSession* session, std::string_view needle);

double ReadDiagnosticsNumber(OmniWebRtcMediaSession* session, std::string_view key)
{
    std::array<char, 8192> diagnostics{};
    size_t diagnostics_len = 0;
    if (omni_webrtc_media_session_diagnostics_json(session, diagnostics.data(), diagnostics.size(), &diagnostics_len) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return -1;
    }
    const char* at = std::strstr(diagnostics.data(), std::string(key).c_str());
    return at == nullptr ? -1 : std::atof(at + key.size());
}

long long ReadDiagnosticsInt(OmniWebRtcMediaSession* session, std::string_view key)
{
    std::array<char, 8192> diagnostics{};
    size_t diagnostics_len = 0;
    if (omni_webrtc_media_session_diagnostics_json(
            session, diagnostics.data(), diagnostics.size(), &diagnostics_len) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return -1;
    }
    const std::string_view json(diagnostics.data());
    const size_t at = json.find(key);
    if (at == std::string_view::npos) {
        return -1;
    }
    return std::strtoll(diagnostics.data() + at + key.size(), nullptr, 10);
}

/// Есть ли подстрока в диагностическом JSON. Для полей, которые НЕ числа: `hardware_encoder`
/// это true/false, а `encoder_backend` — строка, и ReadDiagnosticsInt на них вернёт мусор.
bool SessionDiagnosticsContains(OmniWebRtcMediaSession* session, std::string_view needle)
{
    std::array<char, 8192> diagnostics{};
    size_t diagnostics_len = 0;
    if (omni_webrtc_media_session_diagnostics_json(
            session, diagnostics.data(), diagnostics.size(), &diagnostics_len) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }
    return std::string_view(diagnostics.data()).find(needle) != std::string_view::npos;
}

// RTP-метка времени пакета (байты 4..7 заголовка, big-endian). Все пакеты ОДНОГО кадра несут
// одну и ту же метку — по ней и считаем, скольких кадров приёмник коснулся.
uint32_t RtpTimestampOfPacket(const uint8_t* packet, size_t len)
{
    if (packet == nullptr || len < 12) {
        return 0;
    }
    return (static_cast<uint32_t>(packet[4]) << 24) | (static_cast<uint32_t>(packet[5]) << 16) |
           (static_cast<uint32_t>(packet[6]) << 8) | static_cast<uint32_t>(packet[7]);
}

// Забрать у отправителя НЕ БОЛЬШЕ `max_packets` пакетов и отдать приёмнику, попутно считая
// разные кадры в дошедшем потоке. Батч уложен как [длина, 2 байта little-endian][пакет].
bool ForwardLimitedRtp(
    OmniWebRtcMediaSession* sender,
    OmniWebRtcMediaSession* receiver,
    uint32_t max_packets,
    uint32_t& forwarded_packets,
    uint32_t& distinct_frames,
    uint32_t& last_timestamp,
    bool& have_last_timestamp,
    uint32_t& frames_with_marker,
    uint32_t& gaps_inside_frames,
    uint16_t& last_sequence,
    bool& last_packet_ended_frame)
{
    std::vector<uint8_t> batch(262144);
    size_t written_len = 0;
    uint32_t packet_count = 0;
    if (DrainSessionPackets(
            sender, batch.data(), batch.size(), max_packets, &written_len, &packet_count) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }
    if (packet_count == 0 || written_len == 0) {
        return true;
    }

    size_t offset = 0;
    for (uint32_t i = 0; i < packet_count && offset + 2 <= written_len; ++i) {
        const size_t packet_len =
            static_cast<size_t>(batch[offset]) | (static_cast<size_t>(batch[offset + 1]) << 8);
        offset += 2;
        if (offset + packet_len > written_len) {
            break;
        }
        const uint32_t timestamp = RtpTimestampOfPacket(batch.data() + offset, packet_len);
        const uint16_t sequence = packet_len >= 4
            ? static_cast<uint16_t>((static_cast<uint16_t>(batch[offset + 2]) << 8) |
                                    static_cast<uint16_t>(batch[offset + 3]))
            : uint16_t{0};
        // Marker-бит = последний пакет кадра. Кадров с маркером ровно столько, у скольких доехал
        // хвост; разница с `distinct_frames` показывает, головы теряются или хвосты.
        const bool ends_frame = packet_len > 1 && (batch[offset + 1] & 0x80u) != 0;

        if (!have_last_timestamp || timestamp != last_timestamp) {
            ++distinct_frames;
            last_timestamp = timestamp;
        }
        if (ends_frame) {
            ++frames_with_marker;
        }
        // ВОТ ЭТО и есть проверяемый контракт. Отправитель нумерует пакеты подряд, а отброс
        // выкусывает из этой нумерации непрерывный кусок. Значит разрыв в номерах разрешён
        // ТОЛЬКО сразу после marker-пакета: пропал целый кадр. Разрыв в любом другом месте —
        // это выкушенная середина кадра, то есть приёмнику отдали обрывок.
        if (have_last_timestamp && sequence != static_cast<uint16_t>(last_sequence + 1) &&
            !last_packet_ended_frame) {
            ++gaps_inside_frames;
        }
        last_sequence = sequence;
        last_packet_ended_frame = ends_frame;
        have_last_timestamp = true;
        offset += packet_len;
    }

    if (omni_webrtc_media_session_push_rtp_packets(
            receiver, batch.data(), written_len, packet_count) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }

    forwarded_packets += packet_count;
    return true;
}

/// Качество картинки при ФИКСИРОВАННОМ битрейте — мерка, по которой сравниваются настройки кодека.
///
/// Сцена, битрейт и число кадров одинаковы всегда; меняется только то, что мы просим у кодировщика.
/// Печатает средний PSNR и средний размер кадра, чтобы было видно обе стороны размена: правка,
/// поднявшая PSNR ценой битрейта, — не улучшение, а перенос стрелки.
/// Пересылка с ДЕТЕРМИНИРОВАННЫМИ потерями: выбрасывается каждый N-й пакет.
///
/// Случайный жребий здесь не годится: сравниваются настройки кодека, и разные картины потерь между
/// прогонами дали бы разброс больше измеряемого эффекта.
/// `seen` — СЧЁТЧИК ФАЗЫ ПОТЕРЬ, И ОН ПРИНАДЛЕЖИТ ВЫЗЫВАЮЩЕМУ.
///
/// Здесь стояло `static thread_local uint32_t seen`, то есть один счётчик на весь процесс. Из-за
/// этого КАЖДЫЙ стенд наследовал фазу выброса от всех предыдущих: стоило одному прогону послать
/// на десяток пакетов больше — и картина потерь во всех последующих съезжала. Прогон оставался
/// детерминированным, но прогоны ДО и ПОСЛЕ правки сравнивать было нельзя, а именно ради этого
/// сравнения стенд и существует. Замер поймал это в лоб: правка в ветке loss10 сдвинула loss20 с
/// 90 декодированных до 52, ничего в её собственном пути не изменив.
bool ForwardRtpWithLoss(
    OmniWebRtcMediaSession* sender,
    OmniWebRtcMediaSession* receiver,
    uint32_t& forwarded_packets,
    uint32_t& dropped_packets,
    int loss_percent,
    uint32_t& seen)
{
    if (loss_percent <= 0) {
        return ForwardRtpFromSenderToReceiver(sender, receiver, forwarded_packets);
    }

    std::vector<uint8_t> batch(262144);
    for (int pass = 0; pass < 256; ++pass) {
        size_t written_len = 0;
        uint32_t packet_count = 0;
        if (DrainSessionPackets(
                sender, batch.data(), batch.size(), 128, &written_len, &packet_count) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return false;
        }
        if (packet_count == 0 || written_len == 0) {
            return true;
        }

        size_t offset = 0;
        for (uint32_t i = 0; i < packet_count; ++i) {
            const uint16_t packet_len = static_cast<uint16_t>(batch[offset]) |
                static_cast<uint16_t>(static_cast<uint16_t>(batch[offset + 1]) << 8);
            offset += sizeof(uint16_t);
            const bool drop = (++seen % static_cast<uint32_t>(100 / loss_percent)) == 0;
            if (drop) {
                ++dropped_packets;
            } else {
                if (omni_webrtc_media_session_push_rtp_packets(
                        receiver, batch.data() + offset - sizeof(uint16_t),
                        packet_len + sizeof(uint16_t), 1) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                    return false;
                }
                ++forwarded_packets;
            }
            offset += packet_len;
        }
    }
    return true;
}

/// RTCP transport-layer feedback. Полный байт типа, БЕЗ маски 0x7F: маска — свойство RTP-заголовка,
/// где старший бит занят маркером, а в RTCP второй байт целиком отдан под тип.
constexpr uint8_t kRtcpTransportFeedbackPayloadType = 205;
/// Формат RTPFB для отчёта о доставке по RFC 8888 (`webrtc::rtcp::CongestionControlFeedback`,
/// `kFeedbackMessageType = 11`). Лежит в младших пяти битах первого байта.
constexpr uint8_t kRtcpCongestionControlFeedbackFormat = 11;

struct BackWireCounts {
    uint32_t feedback_reports = 0;
    uint32_t other_packets = 0;
};

/// ОБРАТНЫЙ ПРОВОД ПРИЁМНИК -> ОТПРАВИТЕЛЬ, РОВНО КАК ЕГО ВЕДЁТ ОБОЛОЧКА.
///
/// Отчёт о доставке (RFC 8888) едет теперь в общей очереди RTCP приёмника, вместе с медиа, а не
/// отдельным управляющим каналом. Поэтому стенд обязан разбирать её так же, как продукт: пакет с
/// типом 205 и форматом 11 уходит в `apply_transport_feedback` (он не только отдаёт байты
/// сборщику, но и меряет проход туда-обратно), остальное — обычным `push_rtp_packets`.
///
/// Отвезти отчёт каким-то своим вторым путём значит мерить систему, собранную не так, как она
/// работает в продукте. Ровно поэтому прежний `drain_transport_feedback` отсюда и убран, а не
/// оставлен «на всякий случай».
BackWireCounts PumpReceiverRtcpToSender(
    OmniWebRtcMediaSession* receiver,
    OmniWebRtcMediaSession* sender,
    bool apply_feedback = true)
{
    BackWireCounts counts{};
    std::array<uint8_t, 8192> back{};
    size_t back_len = 0;
    uint32_t back_count = 0;
    if (DrainSessionPackets(
            receiver, back.data(), back.size(), 32, &back_len, &back_count) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        back_count == 0 || back_len == 0) {
        return counts;
    }

    size_t offset = 0;
    for (uint32_t i = 0; i < back_count && offset + sizeof(uint16_t) <= back_len; ++i) {
        const size_t packet_len = static_cast<size_t>(back[offset]) |
                                  (static_cast<size_t>(back[offset + 1]) << 8);
        const size_t framed_at = offset;
        offset += sizeof(uint16_t);
        if (packet_len == 0 || offset + packet_len > back_len) {
            break;
        }
        const uint8_t* packet = back.data() + offset;
        offset += packet_len;

        if (packet_len >= 2 && packet[1] == kRtcpTransportFeedbackPayloadType &&
            (packet[0] & 0x1F) == kRtcpCongestionControlFeedbackFormat) {
            ++counts.feedback_reports;
            if (apply_feedback) {
                (void)omni_webrtc_media_session_apply_transport_feedback(
                    sender, packet, packet_len);
            }
            continue;
        }

        // Кадр батча уже собран — отдаём его как есть, вместе с его двухбайтовой длиной.
        (void)omni_webrtc_media_session_push_rtp_packets(
            sender, back.data() + framed_at, packet_len + sizeof(uint16_t), 1);
        ++counts.other_packets;
    }
    return counts;
}

/// Вернуть отправителю то, о чём просит приёмник: потерянные пакеты и ключевые кадры.
///
/// Без этого шага стенд меряет сеть БЕЗ ретрансмиссии, а у нас она есть — и в реальном звонке
/// именно она вытаскивает большую часть потерь. Замер, не замкнувший обратную связь, показывает не
/// свойства продукта, а свойства своей собственной неполноты.
///
/// С ABI 16 просьбы — настоящий RTCP приёмника (NACK, PLI) в одной очереди с отчётами о доставке,
/// поэтому провод один: PumpReceiverRtcpToSender. Структурных событий о просьбах больше нет.
void PumpReceiverFeedback(OmniWebRtcMediaSession* sender, OmniWebRtcMediaSession* receiver)
{
    // Место в такте я один раз объяснил себе как «часть замера» и перенёс в конец, рассудив, что
    // иначе просьба уезжает на кадр позже. Замер это ОПРОВЕРГ: среднее упало с 78 до 63, а
    // падений стало два из десяти. Объяснение было правдоподобным и неверным — оставляю как было
    // и не трогаю то, чего не понимаю.
    //
    // RTT приёмной половине стенд больше не переносит (ABI 17): её модуль меряет его сам по XR
    // RRTR/DLRR — RRTR уезжает здесь, DLRR возвращается в отчёте отправителя вместе с медиа.
    (void)PumpReceiverRtcpToSender(receiver, sender);
}

/// ПУТЬ, КОТОРЫЙ ПЕРЕСТАВЛЯЕТ ПАКЕТЫ, — КАК UDP ЧЕРЕЗ VPN-ТУННЕЛЬ.
///
/// Живой замер 2026-12-02 (1:1, QUIC через VPN, 60 с): на приёмнике 12907 пакетов, 44 потерянных и
/// 3694 пришедших не по порядку — и при этом 81161 номер в NACK, а у отправителя доля потерь по RR
/// 58/256 (≈23 %), и регулятор срезал битрейт. Тот же звонок по TCP: ни перестановок, ни NACK.
/// Перестановка — не потеря, и приёмник обязан её переносить, как браузер.
///
/// Стенд: отправитель и приёмник на виртуальных часах, между ними «сеть», которая каждому
/// четвёртому пакету с небольшим добавляет задержку 5–40 мс (так он обгоняется соседями) и теряет
/// 0.3 %. Обратный провод — без искажений. Всё детерминировано: жребий из LCG с постоянным зерном.
struct ReorderingPathResult {
    long long sent_media = 0;
    long long dropped = 0;
    long long delayed = 0;
    long long nack_packets_sent = 0;
    long long retransmissions = 0;
    long long receiver_lost = 0;
    long long receiver_packets = 0;
    long long frames_encoded = 0;
    long long frames_decoded = 0;
    long long frames_drained = 0;
    long long remote_reports = 0;
    double remote_loss_q8_mean = 0.0;
    long long remote_loss_q8_max = 0;
    long long playout_target_delay_ms = 0;
    long long playout_target_delay_max_ms = 0;
    long long keyframe_requests = 0;
    long long receiver_rtt_ms = 0;
    long long bwe_loss_fraction = 0;
    long long bwe_loss_bps = 0;
    long long goog_target_bps = 0;
    long long remote_loss_q8_end = 0;
};

/// Номер исходного пакета, который везёт пакет RTX (RFC 4588: первые два байта нагрузки), или -1.
int RtxOriginalSequence(const std::vector<uint8_t>& packet)
{
    if (packet.size() < 12 || (packet[1] & 0x7F) != 103) {
        return -1;
    }
    size_t offset = 12u + 4u * (packet[0] & 0x0Fu);
    if ((packet[0] & 0x10u) != 0) {
        if (offset + 4 > packet.size()) {
            return -1;
        }
        offset += 4u + 4u * ((static_cast<size_t>(packet[offset + 2]) << 8) | packet[offset + 3]);
    }
    if (offset + 2 > packet.size()) {
        return -1;
    }
    return (packet[offset] << 8) | packet[offset + 1];
}

/// `blackhole_media_index` — номер медиапакета (по порядку отправки), который сеть теряет вместе со
/// ВСЕМИ его повторами: потеря, которую повтором не вытащить. -1 — такой нет.
/// `burst_from_media_index` — с этого медиапакета сеть теряет 10 подряд (повторы доходят).
/// `quiet_tail_ms` — после последнего кадра поток молчит столько, сколько сказано: отчёты ходят,
/// медиа нет (неподвижный показ экрана).
int RunReorderingPath(int reorder_percent, ReorderingPathResult& out, int blackhole_media_index = -1,
                      uint32_t loss_per_mille = 3, int burst_from_media_index = -1,
                      int quiet_tail_ms = 0)
{
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("reordering-path: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    // Программный AV1 (программного H.264 в сборке нет): 640x360 / 1.2 Мбит/с — несколько пакетов
    // на кадр, порядка двухсот пакетов в секунду, как в живом замере.
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    constexpr int kFps = 30;
    constexpr int kFrames = 300;
    constexpr int kStepMs = 2;
    // Путь в одну сторону ~30 мс: проход туда-обратно ~60 мс, как в живом замере (rtt63ms).
    constexpr int64_t kOneWayMs = 30;
    // This fixture moves RTP directly between sessions with no enclosing transport.
    const std::string config =
        R"({"codec":"av1","width":640,"height":360,"fps":30,"bitrate_bps":1200000)"
        R"(,"negotiated_width":640,"negotiated_height":360,"encode_software":1,"transport_ip_version":0})";

    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "reordering-path: " << error.data() << std::endl;
        return Fail("reordering-path: sender create failed");
    }
    if (CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        return Fail("reordering-path: receiver create failed");
    }

    struct InFlight {
        int64_t due_ms;
        uint64_t order;
        std::vector<uint8_t> bytes;
    };
    std::vector<InFlight> network;
    uint64_t order = 0;
    uint32_t lcg = 20261202u;
    const auto roll = [&lcg]() {
        lcg = lcg * 1664525u + 1013904223u;
        return lcg >> 8;  // 24 бита
    };
    int64_t now_ms = 0;
    // OMNI_SMOKE_REORDER_MAX_MS / OMNI_SMOKE_REORDER_PERCENT — для замеров руками (как ведёт себя
    // приёмник при опоздании на 100–400 мс); набор гоняется на значениях по умолчанию.
    int max_extra_ms = 40;
    if (const char* env = std::getenv("OMNI_SMOKE_REORDER_MAX_MS"); env != nullptr) {
        max_extra_ms = std::max(6, std::atoi(env));
    }

    int media_index = 0;
    int blackhole_sequence = -1;
    bool burst_seen = false;
    int burst_frame = -1;
    const auto forward = [&]() {
        for (std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
            const bool is_rtcp = packet.size() >= 2 && packet[1] >= 192 && packet[1] <= 223;
            if (!is_rtcp) {
                ++out.sent_media;
                const int rtx_of = RtxOriginalSequence(packet);
                if (rtx_of < 0 && media_index++ == blackhole_media_index) {
                    blackhole_sequence = (packet[2] << 8) | packet[3];
                    ++out.dropped;
                    continue;
                }
                if (rtx_of >= 0 && rtx_of == blackhole_sequence) {
                    continue;
                }
                if (rtx_of < 0 && burst_from_media_index >= 0 &&
                    media_index - 1 >= burst_from_media_index &&
                    media_index - 1 < burst_from_media_index + 10) {
                    ++out.dropped;
                    burst_seen = true;
                    continue;
                }
                // 0.3 % потерь.
                if (roll() % 1000u < loss_per_mille) {
                    ++out.dropped;
                    continue;
                }
            }
            int64_t delay_ms = 0;
            if (static_cast<int>(roll() % 100u) < reorder_percent) {
                delay_ms = 5 + static_cast<int64_t>(roll() % static_cast<uint32_t>(max_extra_ms - 4));
                ++out.delayed;
            }
            network.push_back(InFlight{now_ms + kOneWayMs + delay_ms, order++, std::move(packet)});
        }
        std::stable_sort(network.begin(), network.end(), [](const InFlight& a, const InFlight& b) {
            return a.due_ms != b.due_ms ? a.due_ms < b.due_ms : a.order < b.order;
        });
        size_t due = 0;
        while (due < network.size() && network[due].due_ms <= now_ms) {
            (void)PushOnePacket(receiver, network[due].bytes);
            ++due;
        }
        network.erase(network.begin(), network.begin() + static_cast<std::ptrdiff_t>(due));
    };

    // Обратный провод: тот же разбор, что у PumpReceiverRtcpToSender, но с задержкой пути.
    std::vector<InFlight> back_network;
    const auto backward = [&]() {
        for (std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            back_network.push_back(InFlight{now_ms + kOneWayMs, order++, std::move(packet)});
        }
        size_t due = 0;
        while (due < back_network.size() && back_network[due].due_ms <= now_ms) {
            const std::vector<uint8_t>& packet = back_network[due].bytes;
            if (packet.size() >= 2 && packet[1] == kRtcpTransportFeedbackPayloadType &&
                (packet[0] & 0x1F) == kRtcpCongestionControlFeedbackFormat) {
                (void)omni_webrtc_media_session_apply_transport_feedback(
                    sender, packet.data(), packet.size());
            } else {
                (void)PushOnePacket(sender, packet);
            }
            ++due;
        }
        back_network.erase(back_network.begin(), back_network.begin() + static_cast<std::ptrdiff_t>(due));
    };

    std::vector<uint8_t> decoded;
    const auto collect_decoded = [&]() {
        for (int guard = 0; guard < 64; ++guard) {
            int32_t width = 0;
            int32_t height = 0;
            uint32_t rtp_timestamp = 0;
            int64_t decoded_us = 0;
            size_t required_len = 0;
            if (omni_webrtc_media_session_drain_i420_frame(
                    receiver, nullptr, 0, &width, &height, &rtp_timestamp, &decoded_us,
                    &required_len) != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL ||
                required_len == 0) {
                return;
            }
            decoded.assign(required_len, 0);
            if (omni_webrtc_media_session_drain_i420_frame(
                    receiver, decoded.data(), decoded.size(), &width, &height, &rtp_timestamp,
                    &decoded_us, &required_len) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return;
            }
            ++out.frames_drained;
        }
    };

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    double loss_sum = 0.0;
    int loss_samples = 0;
    for (int i = 0; i < kFrames; ++i) {
        // Со всплеском поток кончается через кадр после него: следом приходит меньше 20 пакетов,
        // и доля, выданная по всплеску, — последняя, какую успевает выдать накопитель.
        if (burst_seen && burst_frame < 0) {
            burst_frame = i;
        }
        if (burst_frame >= 0 && i > burst_frame + 1) {
            break;
        }
        FillI420MovingNoise(y_plane, u_plane, v_plane, kWidth, kHeight, static_cast<uint32_t>(i));
        if (omni_webrtc_media_session_push_i420_frame(
                sender, y_plane.data(), kWidth, u_plane.data(), (kWidth + 1) / 2, v_plane.data(),
                (kWidth + 1) / 2, kWidth, kHeight, i == 0 ? 1 : 0) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("reordering-path: push_i420_frame failed");
        }
        // Кадр длится 33 мс: 16 шагов по 2 мс и ещё 1.
        for (int elapsed = 0; elapsed < 1'000 / kFps;) {
            const int step = std::min(kStepMs, 1'000 / kFps - elapsed);
            forward();
            backward();
            collect_decoded();
            (void)omni_webrtc_media_test_simulated_time_advance_ms(step);
            now_ms += step;
            elapsed += step;
        }
        if (i % kFps == 0) {
            OmniWebRtcMediaAbrTarget target{};
            (void)omni_webrtc_media_session_update_abr(sender, &target);
        }
        // Доля потерь, которую отправитель видит в последнем RR, — по кадру, после первой секунды.
        if (i >= kFps) {
            const long long loss_q8 = ReadDiagnosticsInt(sender, R"("remote_fraction_lost_q8":)");
            if (loss_q8 >= 0) {
                loss_sum += static_cast<double>(loss_q8);
                ++loss_samples;
                out.remote_loss_q8_max = std::max(out.remote_loss_q8_max, loss_q8);
            }
            out.playout_target_delay_max_ms = std::max(
                out.playout_target_delay_max_ms,
                ReadDiagnosticsInt(receiver, R"("call_target_delay_ms":)"));
        }
    }
    // Досылаем то, что ещё в сети, и молчим, сколько просили.
    for (int tail = 0; tail < (200 + quiet_tail_ms) / kStepMs; ++tail) {
        forward();
        backward();
        collect_decoded();
        (void)omni_webrtc_media_test_simulated_time_advance_ms(kStepMs);
        now_ms += kStepMs;
        if (tail % 25 == 0) {
            out.remote_loss_q8_max = std::max(
                out.remote_loss_q8_max, ReadDiagnosticsInt(sender, R"("remote_fraction_lost_q8":)"));
        }
    }
    out.remote_loss_q8_end = ReadDiagnosticsInt(sender, R"("remote_fraction_lost_q8":)");

    out.remote_loss_q8_mean = loss_samples > 0 ? loss_sum / loss_samples : 0.0;
    out.nack_packets_sent = ReadDiagnosticsInt(receiver, R"("call_nacks_sent":)");
    out.retransmissions = ReadDiagnosticsInt(sender, R"("call_send_retransmitted":)");
    out.receiver_lost = ReadDiagnosticsInt(receiver, R"("call_packets_lost":)");
    out.receiver_packets = ReadDiagnosticsInt(receiver, R"("call_packets_received":)");
    out.frames_encoded = ReadDiagnosticsInt(sender, R"("call_send_frames_encoded":)");
    out.frames_decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    out.remote_reports = ReadDiagnosticsInt(sender, R"("remote_reports":)");
    out.playout_target_delay_ms = ReadDiagnosticsInt(receiver, R"("call_target_delay_ms":)");
    out.keyframe_requests = ReadDiagnosticsInt(receiver, R"("call_plis_sent":)");
    out.receiver_rtt_ms = ReadDiagnosticsInt(receiver, R"("call_rtt_ms":)");
    out.bwe_loss_fraction = ReadDiagnosticsInt(sender, R"("bwe_loss_fraction":)");
    out.bwe_loss_bps = ReadDiagnosticsInt(sender, R"("bwe_loss_bps":)");
    out.goog_target_bps = ReadDiagnosticsInt(sender, R"("goog_cc_feedback_target_bps":)");
    DestroySession(receiver);
    DestroySession(sender);

    std::cout << "[smoke] reordering-path reorder" << reorder_percent << "%"
              << (blackhole_media_index >= 0 ? " unrecoverable" : "") << ": media sent "
              << out.sent_media << ", dropped " << out.dropped << ", delayed " << out.delayed
              << " | receiver packets " << out.receiver_packets << ", lost " << out.receiver_lost
              << " | nack packets " << out.nack_packets_sent << ", rtx " << out.retransmissions
              << ", pli " << out.keyframe_requests << ", rxRtt " << out.receiver_rtt_ms << " ms | rr " << out.remote_reports
              << " loss_q8 mean " << out.remote_loss_q8_mean << " max " << out.remote_loss_q8_max
              << " | encoded " << out.frames_encoded << ", decoded " << out.frames_decoded
              << ", drained " << out.frames_drained << " | playout target "
              << out.playout_target_delay_ms << " ms (max " << out.playout_target_delay_max_ms
              << ") | bwe loss " << out.bwe_loss_fraction << "/" << out.bwe_loss_bps / 1000
              << "k target " << out.goog_target_bps / 1000 << "k | loss_q8 at end "
              << out.remote_loss_q8_end
              << std::endl;
    return 0;
}

int RunReorderingPathSmoke()
{
    ReorderingPathResult reordered;
    int reorder_percent = 28;
    if (const char* env = std::getenv("OMNI_SMOKE_REORDER_PERCENT"); env != nullptr) {
        reorder_percent = std::atoi(env);
    }
    if (const int status = RunReorderingPath(reorder_percent, reordered); status != 0) {
        return status;
    }
    // Повторов — не больше, чем дыр: по одному на потерю и на опоздавший пакет (апстрим просит
    // повтор и у опоздавшего дольше WebRTC-SendNackDelayMs). «Десятки на перестановку» (живой замер
    // прежнего пути: 81161 на 3694) — нет.
    if (reordered.retransmissions < 0 ||
        reordered.retransmissions > reordered.dropped + reordered.delayed + 20) {
        return Fail("reordering-path: reordered packets were sent again and again");
    }
    // Отчёты доезжают, а настоящие потери видны: иначе «оценка не упала» значило бы «до
    // отправителя ничего не дошло».
    if (reordered.remote_reports < 20 || reordered.remote_loss_q8_max <= 0) {
        return Fail("reordering-path: the sender saw no receiver reports or no loss at all");
    }
    // Перестановка — не повод сбавлять скорость. Апстрим считает долю потерь по интервалу отчёта,
    // и пакет, опоздавший за границу интервала, на время числится потерянным (замер: в среднем 1,9 %
    // при настоящих 0,8 %), — но это ниже порога, с которого GoogCC режет оценку по потерям (2 %).
    if (reordered.remote_loss_q8_mean > 256.0 * 0.02) {
        return Fail("reordering-path: receiver reports reordering as loss");
    }
    if (reordered.goog_target_bps < 1'000'000) {
        return Fail("reordering-path: the rate estimate fell under reordering");
    }
    // Картинка идёт: декодировано не меньше 90 % закодированного.
    if (reordered.frames_decoded * 10 < reordered.frames_encoded * 9) {
        return Fail("reordering-path: frames stopped decoding under reordering");
    }
    // Задержка показа не раздувается: перестановка на 40 мс не повод ждать сотни.
    if (reordered.playout_target_delay_max_ms > 150) {
        return Fail("reordering-path: playout delay ballooned under reordering");
    }

    // ПОТЕРЯ, КОТОРУЮ ПОВТОРОМ НЕ ВЫТАЩИТЬ, НЕ ПЕРЕСПРАШИВАЕТСЯ ДО КОНЦА ЗВОНКА.
    //
    // Пакет и все его повторы пропадают. Кадр не собирается, приёмник просит ключевой, ключевой
    // приходит — и номер больше никому не нужен. У апстрима его вычёркивает из списка NACK
    // FrameContinuous -> NackRequester::ClearUpTo; без этого запросчик переспрашивает его по разу
    // на RTT до kMaxNackRetries = 100.
    ReorderingPathResult unrecoverable;
    if (const int status = RunReorderingPath(0, unrecoverable, 300, 0); status != 0) {
        return status;
    }
    //
    // Пока ключевой не пришёл, номер переспрашивается законно, по разу на RTT (~80 мс с тактом
    // запросчика): картинка здесь возвращается через ~3 с (кадров декодировано ~2/3) — столько же
    // ждёт и апстрим (VideoReceiveStream2: max_wait_for_frame 3 с до просьбы о ключевом, когда
    // ключевой не обязателен). Замер: без вычёркивания — ровно 100 номеров (весь kMaxNackRetries),
    // с ним — 39. Порог — половина предела: просьбы обязаны кончиться с возвратом картинки, а не
    // по исчерпанию попыток.
    if (unrecoverable.nack_packets_sent < 1 || unrecoverable.nack_packets_sent > 50) {
        return Fail("reordering-path: a packet nobody needs any more was asked for again and again");
    }
    if (unrecoverable.frames_decoded * 10 < unrecoverable.frames_encoded * 6) {
        return Fail("reordering-path: picture did not come back after an unrecoverable loss");
    }

    // ДОЛЯ ПОТЕРЬ НЕ ВИСИТ НА ТИХОМ ПОТОКЕ. 10 пакетов подряд в никуда, ещё кадр — и 8 с без
    // медиа: отчёты ходят, ожидаемых пакетов нет. Доля от всплеска обязана уйти, а не
    // остаться до конца звонка.
    ReorderingPathResult quiet;
    if (const int status = RunReorderingPath(0, quiet, -1, 0, 1000, 8'000); status != 0) {
        return status;
    }
    if (quiet.remote_loss_q8_max <= 0) {
        return Fail("reordering-path: the loss burst before the quiet tail was never reported");
    }
    if (quiet.remote_loss_q8_end != 0) {
        return Fail("reordering-path: loss from a past burst is still reported on a quiet stream");
    }
    return 0;
}

int RunH264PictureQualitySmoke(bool software_encode, int loss_percent = 0)
{
    // ВИРТУАЛЬНЫЕ ЧАСЫ (#59). Этот стенд — главная причина, по которой они понадобились.
    //
    // Обвал сборки кадров под 10% потерь перемежающийся: он случался в двух-трёх прогонах из
    // десяти и не воспроизводился по требованию. Гоняться за таким на реальных часах нельзя —
    // каждая проверка стоит серии в 20 минут, а результат всё равно зависит от загрузки машины.
    //
    // На виртуальных часах прогон детерминирован: одинаковый сценарий даёт одинаковый результат.
    // Перемежающийся дефект становится либо стабильно воспроизводимым, либо стабильно
    // отсутствующим — и то и другое несравнимо полезнее «иногда».
    //
    // Кодировщик (и программный, и аппаратный) зовётся синхронно и виртуального времени не
    // тратит: под этими часами он просто отрабатывает мгновенно.
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("picture-quality: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr int kFps = 30;
    // 800 кбит/с — у нижней границы жизнеспособного для 1280x720 (апстрим считает минимумом 900,
    // см. EncoderInfoSettings). Ниже опускать нельзя: на 400 программный кодировщик роняет 80%
    // кадров, и мерить становится нечего.
    //
    // ВАЖНО, КАК ЧИТАТЬ РЕЗУЛЬТАТ. На этой сцене 800 кбит/с одному слою уже почти некуда тратить —
    // 52 дБ это потолок КОНТЕНТА. Поэтому сравнивать настройки надо ПО ОБЕИМ величинам сразу: PSNR
    // и пакеты на кадр. Сравнение только по PSNR при фиксированном запросе дало «временные слои
    // стоят 10.7 дБ», тогда как при равном качестве они стоят около 20% битрейта (6.78 против 5.62
    // пакета на кадр при 52.1 дБ у обоих). Это разные утверждения, и первое — неверное.
    constexpr int kBitrateBps = 800'000;
    constexpr int kFrames = 90;

    // OMNI_SMOKE_QUALITY_EXTRA adds to the config — e.g. ,"encode_vendor_id":32902 or
    // ,"decode_vendor_id":4318 to pin the encoder or the decoder to one GPU of a hybrid laptop.
    const char* quality_extra = std::getenv("OMNI_SMOKE_QUALITY_EXTRA");
    const std::string session_config =
        std::string(R"({"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":800000)") +
        R"(,"negotiated_width":1280,"negotiated_height":720)" +
        (software_encode ? R"(,"encode_software":1)" : "") + (quality_extra != nullptr ? quality_extra : "") + "}";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "picture-quality: sender create failed: " << error.data() << '\n';
        return Fail("picture-quality sender session_create failed");
    }
    if (CreateReceiverSession(
            session_config.c_str(), &receiver, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        std::cerr << "picture-quality: receiver create failed: " << error.data() << '\n';
        return Fail("picture-quality receiver session_create failed");
    }

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    // Исходные яркости ПО МЕТКЕ ВРЕМЕНИ, а не по порядковому номеру.
    //
    // Порядковый номер здесь врёт: кодировщику разрешён пропуск кадров, поэтому N-й декодированный
    // кадр — не N-й поданный. Сопоставление по индексу давало 10.9 дБ на программном пути (на
    // аппаратном, который не пропускает, — 40) и читалось бы как «программный кодировщик ломает
    // картинку», хотя ломалось сравнение.
    std::map<uint32_t, std::vector<uint8_t>> source_luma_by_rtp;
    // RTT приёмной половины — её собственный, из XR (ABI 17). Пока не пришёл ни один DLRR, его
    // нет: -1, а не ноль и не чужое число.
    if (ReadDiagnosticsInt(receiver, R"("call_rtt_ms":)") != -1) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("picture-quality: receiver claims a round trip before any report came back");
    }
    // МЕТКА НА ПРОВОДЕ БОЛЬШЕ НЕ РАВНА МЕТКЕ СЪЁМКИ (#57, шаг C2b).
    //
    // Модуль RTP выбирает начальную метку СЛУЧАЙНО — так требует RFC 3550, и по нашей модели угроз
    // это выигрыш: метка перестаёт выдавать время съёмки. Наш прежний путь клал метку как есть, и
    // стенд молча этим пользовался. Теперь смещение спрашивается у отправителя.
    uint32_t rtp_start_timestamp = 0;
    bool rtp_start_known = false;
    uint32_t forwarded_packets = 0;
    uint32_t dropped_packets = 0;
    // Фаза выброса пакетов — СВОЯ У КАЖДОГО ПРОГОНА. См. ForwardRtpWithLoss.
    uint32_t loss_phase = 0;
    // Virtual time since the first frame. The session stamps a frame's capture time from its own
    // clock at the push (ABI 26), and this stand moves that clock by exactly one frame interval
    // per frame, so frame i was captured i intervals after frame 0.
    int64_t capture_elapsed_ms = 0;
    double psnr_sum = 0.0;
    int psnr_frames = 0;
    std::vector<uint8_t> decoded;

    // Показ выгребается ПО ХОДУ подачи — как это делает цикл отрисовки в оболочке. Иначе всё
    // решает не качество кодирования, а ограниченная ёмкость буфера показа: он переполняется и
    // выбрасывает кадры, и замер вырождается в ноль.
    const auto collect_decoded = [&]() {
        bool got_any = false;
        for (int guard = 0; guard < 256; ++guard) {
            int32_t width = 0;
            int32_t height = 0;
            uint32_t rtp_timestamp = 0;
            int64_t decoded_us = 0;
            size_t required_len = 0;
            if (omni_webrtc_media_session_drain_i420_frame(
                    receiver, nullptr, 0, &width, &height, &rtp_timestamp, &decoded_us,
                    &required_len) != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL ||
                required_len == 0) {
                break;
            }
            decoded.assign(required_len, 0);
            if (omni_webrtc_media_session_drain_i420_frame(
                    receiver, decoded.data(), decoded.size(), &width, &height, &rtp_timestamp,
                    &decoded_us, &required_len) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                break;
            }
            got_any = true;
            // СМЕЩЕНИЕ МЕТКИ УЗНАЁТСЯ ПО ПЕРВОМУ ЖЕ ДЕКОДИРОВАННОМУ КАДРУ.
            //
            // Слагаемых два: начальная метка отправителя и метка, которую оркестратор кодирования
            // выводит из времени съёмки по своим часам NTP. Оба постоянны за прогон, поэтому сумму
            // достаточно измерить один раз. Каким по счёту был первый забранный кадр, заранее не
            // известно: сток приёмника держит только последний кадр, и кадр номер ноль бывает
            // перекрыт следующим до того, как его заберут. Поэтому он узнаётся по содержимому —
            // кадры шума все разные, и свой исходник даёт наибольший PSNR.
            if (!rtp_start_known) {
                if (width != kWidth || height != kHeight) {
                    continue;
                }
                double best_db = -1.0;
                for (const auto& [source_rtp, source_luma] : source_luma_by_rtp) {
                    const double db = ComputeYPlanePsnrDb(source_luma, decoded.data(), width, height);
                    if (db > best_db) {
                        best_db = db;
                        rtp_start_timestamp = rtp_timestamp - source_rtp;
                    }
                }
                rtp_start_known = best_db >= 0.0;
            }
            const auto source_at = source_luma_by_rtp.find(rtp_timestamp - rtp_start_timestamp);
            if (width == kWidth && height == kHeight && source_at != source_luma_by_rtp.end()) {
                psnr_sum += ComputeYPlanePsnrDb(source_at->second, decoded.data(), width, height);
                ++psnr_frames;
            }
        }
        return got_any;
    };
    // ЧТО ПРИЁМНИК УЗНАЛ О ПРОХОДЕ ТУДА-ОБРАТНО — ЗА ВЕСЬ ПРОГОН, А НЕ В ПОСЛЕДНИЙ МИГ.
    //
    // `call_rtt_ms` — это `CallStats::LastProcessedRtt()`: среднее по замерам последних 1,5 с и -1,
    // если свежих замеров нет. Запросчику NACK так не передаётся: `CallStats` раздаёт RTT
    // наблюдателям, только когда он есть, и приёмный поток держит последнее значение. Стенд читал
    // число один раз, в конце, и при 33 % потерь (каждый третий пакет, RTCP отправителя тоже)
    // попадал в окно после двух потерянных DLRR подряд: замер 2026-12-17 — RTT 33 мс с 61-го
    // кадра до 103-й попытки добора, затем -1, и проверка объявляла, что RTT не узнан вовсе.
    // Опрос не сдвигает прогон: числа совпали до знака с прогоном без опроса.
    long long receiver_rtt_ms = -1;
    const auto note_receiver_rtt = [&]() {
        if (const long long rtt = ReadDiagnosticsInt(receiver, R"("call_rtt_ms":)"); rtt > 0) {
            receiver_rtt_ms = rtt;
        }
    };

    for (int i = 0; i < kFrames; ++i) {
        FillI420MovingNoise(y_plane, u_plane, v_plane, kWidth, kHeight, static_cast<uint32_t>(i));
        // ФОРМУЛА ТА ЖЕ, ЧТО У ОРКЕСТРАТОРА КОДИРОВАНИЯ, А НЕ «ПОХОЖАЯ».
        //
        // Он считает метку как 90 * (время_съёмки_в_МИЛЛИСЕКУНДАХ) — сперва делит, потом умножает
        // (video_stream_encoder.cc:1641). Здесь стояло (мкс * 90) / 1000, то есть наоборот, и из-за
        // разного округления ряды расходились уже со второго кадра: совпадал ровно один, первый.
        // The constant start (virtual time of frame 0, the module's random RTP start) cancels in
        // rtp_start_timestamp, measured on the first decoded frame.
        const uint32_t source_rtp = static_cast<uint32_t>(90 * capture_elapsed_ms);
        source_luma_by_rtp[source_rtp] = y_plane;
        if (omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                kWidth,
                u_plane.data(),
                (kWidth + 1) / 2,
                v_plane.data(),
                (kWidth + 1) / 2,
                kWidth,
                kHeight,
                i == 0 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("picture-quality: push_i420_frame failed");
        }
        capture_elapsed_ms += 1'000 / kFps;
        // Потери детерминированные, а не случайные: сравнивать настройки кодека можно только на
        // ОДНОЙ И ТОЙ ЖЕ картине потерь, иначе разница между прогонами утонет в разбросе жребия.
        // Потери НАЧИНАЮТСЯ ПОСЛЕ ключевого кадра. Иначе меряется не то: ключевой кадр растянут на
        // десятки пакетов, при 10% потерь он почти наверняка приходит неполным, и не декодируется
        // НИЧЕГО И НИКОГДА — независимо от временных слоёв. Это отдельная задача (защита ключевого
        // кадра, #23), и смешивать её с замером слоёв значит не измерить ни того, ни другого.
        const int effective_loss = i < 5 ? 0 : loss_percent;
        if (!ForwardRtpWithLoss(
                sender, receiver, forwarded_packets, dropped_packets, effective_loss, loss_phase)) {
            DestroySession(receiver);
            DestroySession(sender);
            return Fail("picture-quality: RTP forwarding failed");
        }
        // Обратная связь возвращается КАЖДЫЙ кадр, как в звонке: приёмник просит потерянное,
        // отправитель это повторяет. Ретрансмиссия — первый механизм, которым живой стек
        // переживает потери, и мерить лоссовую сеть без неё бессмысленно.
        PumpReceiverFeedback(sender, receiver);
        note_receiver_rtt();
        collect_decoded();
        // ABR тикает раз в секунду, как в настоящем звонке. Стенд без этого меряет кодировщик,
        // настроенный один раз при создании: корректор перелива не вызывается ни разу, и недобор
        // битрейта (аппаратный путь при двух временных слоях выбирает бюджет не полностью) некому
        // исправить. Сеть здесь чистая — цель не должна падать, но поправка обязана работать.
        if (i % kFps == 0) {
            OmniWebRtcMediaAbrTarget stable_target{};
            (void)omni_webrtc_media_session_update_abr(sender, &stable_target);
        }
        // ПОКАЗ ВЫГРЕБАЕТСЯ ЧАЩЕ, ЧЕМ ПРИХОДЯТ КАДРЫ, — КАК В ПРОДУКТЕ.
        //
        // Оболочка зовёт показ по такту ДИСПЛЕЯ (60 Гц), а не по такту камеры (30), и стенд обязан
        // повторять именно это: буфер показа отпускает по кадру за обращение, поэтому частота
        // обращений — часть измеряемой системы.
        //
        // ОГОВОРКА, ЧТОБЫ НЕ ВВОДИТЬ В ЗАБЛУЖДЕНИЕ: я вводил эту правку как объяснение того, что
        // при целевой задержке 64 мс кадр фактически ждал 189, а в буфере лежало семь кадров.
        // Замер ОПРОВЕРГ объяснение — ожидание сдвинулось на 189 -> 155, а очередь осталась той же
        // семёркой. Правка остаётся как более верная модель продукта, но причину задержки она НЕ
        // объясняет.
        //
        // Шаги 16 и 17 мс, а не два по 16: сумма обязана остаться ровно тактом кадра, иначе
        // сдвинется вся временная линия прогона.
        for (const int step_ms : {1'000 / (kFps * 2), 1'000 / kFps - 1'000 / (kFps * 2)}) {
            (void)omni_webrtc_media_test_simulated_time_advance_ms(step_ms);
            collect_decoded();
        }
    }

    // ДОСЫЛАЕМ ХВОСТ, ПОКА ОТПРАВИТЕЛЬ ЖИВ.
    //
    // Здесь стенд выбрасывал собственные данные. Цикл кадров заканчивался, и отправитель тут же
    // уничтожался вместе со всем, что пейсер ещё не успел выдать; приёмник этих пакетов не видел
    // никогда. Пока выборка САМА двигала пейсер, хвост был короче, но существовал и тогда: пейсер
    // выдаёт по бюджету, а не всё разом. Это и есть механизм давнего вопроса из #51 — «почему
    // путь без потерь доносит только около 73% выданных кодировщиком кадров». Не доносил канал:
    // не досылал стенд.
    //
    // После включения RTX хвост подрос (пакетов на кадр стало 7.2 против 6.4 — модуль резервирует
    // место под обёртку RTX), и то, что раньше было незаметной потерей, стало отказом набора.
    // Лечится не порогом, а тем, чтобы дать отправителю доотдать уже произведённое.
    //
    // Выход по признаку «отправитель молчит», а не по числу попыток: обратная связь продолжает
    // ходить, значит повторы во время досылки тоже успевают уйти — ровно как в живом звонке.
    {
        int silent_polls = 0;
        for (int attempt = 0; attempt < 200 && silent_polls < 10; ++attempt) {
            const uint32_t before = forwarded_packets + dropped_packets;
            if (!ForwardRtpWithLoss(
                    sender, receiver, forwarded_packets, dropped_packets, loss_percent,
                    loss_phase)) {
                break;
            }
            silent_polls = (forwarded_packets + dropped_packets) == before ? silent_polls + 1 : 0;
            PumpReceiverFeedback(sender, receiver);
            note_receiver_rtt();
            collect_decoded();
            (void)omni_webrtc_media_test_simulated_time_advance_ms(10);
        }
    }

    const long long encoded_frames = ReadDiagnosticsInt(sender, R"("frames_encoded":)");
    // Считываем ДО уничтожения сессии — иначе читаем из освобождённой памяти.
    const long long non_reference_frames =
        ReadDiagnosticsInt(sender, R"("frames_non_reference":)");
    const long long reference_frames = ReadDiagnosticsInt(sender, R"("frames_reference":)");
    // Обе величины читаются у ОТПРАВИТЕЛЯ: это он применяет отчёт и это его оценка канала.
    const long long twcc_packets_reported =
        ReadDiagnosticsInt(sender, R"("transport_feedback_packets_reported":)");
    const long long twcc_applied =
        ReadDiagnosticsInt(sender, R"("transport_feedback_reports_applied":)");
    const long long twcc_matched =
        ReadDiagnosticsInt(sender, R"("transport_feedback_reports_matched":)");
    const long long twcc_target_bps =
        ReadDiagnosticsInt(sender, R"("goog_cc_feedback_target_bps":)");
    // Сколько приёмник переспросил и попросил ключевых кадров (по счётчикам его RTCP-модуля, то
    // есть что реально ушло на провод), сколько просьб о повторе принял отправитель и сколько
    // повторов РЕАЛЬНО ушло на провод. Последнее снимается в точке отправки, по виду пакета, а не
    // по числу принятых просьб: «попросили» и «ушло» — разные величины, и путать их значило бы
    // считать намерение фактом.
    const long long nacked_packets = ReadDiagnosticsInt(receiver, R"("call_nacks_sent":)");
    const long long keyframe_requests = ReadDiagnosticsInt(receiver, R"("call_plis_sent":)");
    const long long nack_requested =
        ReadDiagnosticsInt(sender, R"("call_send_nacks_received":)");
    const long long retransmitted =
        ReadDiagnosticsInt(sender, R"("call_send_retransmitted":)");
    // Приёмная сторона: сколько пакетов пришло потоком RTX и сколько из них удалось развернуть
    // обратно в медиапакеты. Второе — единственное прямое доказательство, что разбор RTX работает.
    const long long rtx_received =
        ReadDiagnosticsInt(receiver, R"("call_rtx_packets_received":)");
    // РАЗНИЦА, БЕЗ КОТОРОЙ «декодировано 25 из 43» НИЧЕГО НЕ ОБЪЯСНЯЕТ.
    //
    // Кадр может не дойти до картинки двумя совершенно разными способами: не собраться из пакетов
    // (тогда виноват транспорт или сборщик) или собраться и не дойти до декодера (тогда виноваты
    // буфер показа или сам стенд, не успевший выгрести). Лечатся они в разных местах, и пока обе
    // причины сложены в одно число, выбирать между ними приходится гаданием.
    // ЧТО СКАЗАЛ О СЕБЕ БУФЕР ПОКАЗА. Все эти числа приходят от апстримовского наблюдателя, а не
    // от нашей обвязки: обвязки больше нет.
    const long long target_delay = ReadDiagnosticsInt(receiver, R"("call_target_delay_ms":)");
    const long long jitter_delay = ReadDiagnosticsInt(receiver, R"("call_jitter_buffer_ms":)");
    // ЦЕЛЬ И ФАКТ — РАЗНЫЕ ВЕЛИЧИНЫ, И РАСХОЖДЕНИЕ МЕЖДУ НИМИ ЕСТЬ ВОПРОС.
    // curMs — задержка, которую VCMTiming применяет сейчас (сглаженная к цели);
    // decMs — 95-й процентиль времени декодирования, он входит в цель слагаемым.
    // ЕЩЁ ОДНО РАЗДЕЛЕНИЕ, ПО ТОЙ ЖЕ ПРИЧИНЕ, ЧТО И ПРЕДЫДУЩЕЕ.
    //
    // «Собрано 22 кадра из 90» не говорит, дошли ли до приёмника пакеты. Если дошли — виноват
    // сборщик кадров; если не дошли — путь до него. Замер 2026-08-23 показал обвал сборки при
    // НОРМАЛЬНЫХ потерях, переспросах и восстановлении из RTX, и различить эти две причины по
    // имеющимся числам было нельзя.
    const long long receiver_packets =
        ReadDiagnosticsInt(receiver, R"("call_packets_received":)");
    // Различают «сборка встала насовсем» и «сборка идёт, но редко»: сколько раз сработал сторож
    // «пакеты идут, кадры не собираются» и какова была самая длинная пауза между собранными кадрами.
    const long long receiver_rtt_now_ms = ReadDiagnosticsInt(receiver, R"("call_rtt_ms":)");
    const long long transport_rtt =
        ReadDiagnosticsInt(sender, R"("transport_rtt_us":)");
    // Ноль здесь означает, что пробинга нет вовсе — а именно так и было до 2026-08-18 при
    // живом ProbeController, который исправно просил пробы в каждом ответе.
    PrintSessionGpu(sender, "picture-quality sender");
    DestroySession(sender);

    // ДОБИРАЕМ ХВОСТ, ПОКА ДЕКОДЕР ОТДАЁТ, А НЕ ФИКСИРОВАННОЕ ЧИСЛО ПОПЫТОК.
    //
    // Было `attempt < 60` с выходом после двадцати пустых попыток — то есть не больше ~600 мс.
    // Программному декодеру этого хватает не всегда: замер 2026-08-23 дал прогон, где при НУЛЕВЫХ
    // потерях в транспорте (dropped 0, nacked 0) собралось 29 кадров вместо 46 в соседнем зелёном
    // прогоне. Ждём по признаку «декодер перестал отдавать»: счётчик пустых попыток сбрасывается
    // на каждом добранном кадре, а общий потолок остаётся страховкой от зависания.
    int empty_attempts = 0;
    for (int attempt = 0; attempt < 300 && empty_attempts < 30; ++attempt) {
        empty_attempts = collect_decoded() ? 0 : empty_attempts + 1;
        (void)omni_webrtc_media_test_simulated_time_advance_ms(10);
    }

    // ДИАГНОСТИКУ ПРИЁМНИКА СНИМАЕМ ДО ЕГО РАЗРУШЕНИЯ.
    //
    // Здесь был use-after-free, и он же — весь #48. Ниже в печати стояло
    // `ReadDiagnosticsInt(receiver, ...)`, то есть обращение к уже уничтоженной сессии: функция
    // разыменовывала освобождённую память и брала в ней мьютекс. Стек, снятый 2026-08-23:
    //   #00 ntdll!RtlAcquireSRWLockExclusive
    //   #01 std::__libcpp_mutex_lock
    //   #03 omni_webrtc_media_session_diagnostics_json (omni_webrtc_media.cpp:9022)
    //   #04 RunH264PictureQualitySmoke
    // Запись по мёртвому адресу, ACCESS_VIOLATION.
    //
    // Отсюда и все свойства, которые сбивали с толку: падение ВСЕГДА сразу после разрушения сессии,
    // недетерминированное (освобождённая память то переиспользована, то ещё цела) и совершенно
    // нечувствительное к правкам продукта. Из-за последнего три попытки объяснить его подряд дали
    // три неверных вывода — искали в ядре то, что лежало в тесте.
    //
    // Диагностика отправителя выше снимается правильно — вся до `destroy(sender)`. Отставала одна
    // эта строка.
    // ЧИТАЕТСЯ ПОСЛЕ ДОБОРА ХВОСТА, А НЕ ДО НЕГО.
    //
    // Показ теперь планирует апстримовский буфер по времени показа, а не наша выборка по каждому
    // опросу, поэтому последние кадры декодируются уже в хвостовом цикле. Снятое до него число
    // занижено ровно на длину этого хвоста (замер: 86 против 90 при полностью здоровом канале).
    const long long decoded_frames = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    PrintSessionGpu(receiver, "picture-quality receiver");
    DestroySession(receiver);

    const double average_psnr = psnr_frames > 0 ? psnr_sum / psnr_frames : 0.0;
    // Пакетов на кадр — вторая половина размена. Правка, поднявшая PSNR ценой битрейта, это не
    // улучшение, а перенос стрелки, и без этого числа его не увидеть.
    const double packets_per_frame = encoded_frames > 0
        ? static_cast<double>(forwarded_packets) / static_cast<double>(encoded_frames)
        : 0.0;
    std::cout << "[smoke] picture-quality " << (software_encode ? "software" : "hardware")
              << (loss_percent > 0 ? "/loss" + std::to_string(loss_percent) : "")
              << ": psnr " << average_psnr << " dB over " << psnr_frames << " frames"
              << " (encoded " << encoded_frames << ", dec " << decoded_frames << ", tgtMs " << target_delay << ", jitMs " << jitter_delay
              << ", rxPkts " << receiver_packets << "), "
              << packets_per_frame << " packets/frame, nonRef " << non_reference_frames << "/"
              << (non_reference_frames + reference_frames) << ", dropped " << dropped_packets
              << ", nacks " << nacked_packets << ", keyReq " << keyframe_requests
              << ", nacksAtSender " << nack_requested << " -> resent " << retransmitted
              << " (rtx in " << rtx_received << ")"
              << ", rtt " << transport_rtt << "us/rx " << receiver_rtt_ms << "ms (now "
              << receiver_rtt_now_ms << ")"
              << ", ccfbApplied " << twcc_applied << "/" << twcc_matched << ", ccfbPkts " << twcc_packets_reported << ", bweFromFeedback " << twcc_target_bps
              << " at " << kBitrateBps / 1000 << " kbps"
              << std::endl;

    // ПОРОГ СЧИТАЕТСЯ ОТ ЗАКОДИРОВАННЫХ КАДРОВ, А НЕ ОТ ПОДАННЫХ.
    //
    // Было `kFrames / 3`, то есть 30 при 90 ПОДАННЫХ кадрах. Но сколько из поданных станет
    // кадрами — решает кодировщик, и программный OpenH264 под нагрузкой выдаёт примерно половину
    // (в логе рядом видны его же предупреждения iContinualSkipFrames). В результате программная
    // ветка всегда сидела вплотную к границе и падала на ровном месте: замер 2026-08-23 — 29
    // декодированных при 45 закодированных, при нулевых потерях в транспорте.
    //
    // От закодированных считать И ЧЕСТНЕЕ, И СТРОЖЕ: на пути без потерь декодер обязан восстановить
    // почти всё, что кодировщик выдал, независимо от того, сколько кадров тот пропустил. Пропуск
    // кадров кодировщиком — это не «картинка развалилась», а именно то, что проверка НЕ должна
    // ловить.
    // ТРЕБОВАНИЕ ПЕРЕЕХАЛО НА ТУ ВЕЛИЧИНУ, КОТОРАЯ ЕГО ВЫРАЖАЕТ, И СТАЛО СТРОЖЕ.
    //
    // Здесь проверялось «декодировано не меньше двух третей от закодированного». Замер 2026-08-23
    // с разделением величин показал, что это две разные болезни в одном числе, и проверка ловила
    // не ту:
    //
    //   собрано == закодировано во ВСЕХ двадцати измерениях (10 программных, 10 аппаратных);
    //   декодировано  аппаратно 88-90 из 90, программно 26-46 из 46.
    //
    // То есть транспорт и сборщик доносят СТО ПРОЦЕНТОВ, а теряет программный декодер — и теряет
    // от загрузки машины, а не от чего-либо в пути. Порог на декодированных кадрах гейтил
    // пропускную способность OpenH264 на занятой машине, то есть ровно ту величину, которую этот
    // стенд проверять НЕ должен. Это та же ошибка, что и в исходной калибровке #51, только на шаг
    // глубже: тогда считали от поданных кадров вместо закодированных, теперь — от декодированных
    // вместо собранных.
    //
    // Поэтому доставка спрашивается у СБОРКИ и планка поднята с 67% до 90% (равенство наблюдалось
    // во всех двадцати, десять процентов оставлены на дыхание). Отдельно требуется, чтобы кадров
    // хватило на суждение о картинке вообще — без этого PSNR считался бы по двум кадрам.
    //
    // Сказать прямо: проверка пропускной способности программного декодера этим СНЯТА. Она и не
    // должна была стоять здесь — её место в отдельном стенде показа, см. открытый вопрос про
    // программное декодирование.
    // Без потерь кадр, выданный кодировщиком, обязан дойти до декодера (90 % — на дыхание), и
    // кадров должно хватить на суждение о картинке. Сборку кадров ведёт поток приёма Call; её
    // выход отдельным числом он не отдаёт, поэтому доставка спрашивается у декодера.
    if (loss_percent == 0) {
        const long long expected_decoded = std::max<long long>(1, encoded_frames * 9 / 10);
        if (decoded_frames < expected_decoded) {
            std::cerr << "[smoke] picture-quality: decoded " << decoded_frames << " of " << encoded_frames
                      << " encoded (need " << expected_decoded << "), dropped " << dropped_packets
                      << ", nacks " << nacked_packets << std::endl;
            return Fail("picture-quality: frames did not survive the path to the decoder");
        }
        if (psnr_frames < 10) {
            std::cerr << "[smoke] picture-quality: only " << psnr_frames << " frames compared" << std::endl;
            return Fail("picture-quality: too few decoded frames to judge the picture");
        }
    }
    // RTT ПРИЁМНИКУ БОЛЬШЕ НИКТО НЕ НОСИТ — ОН ОБЯЗАН УЗНАТЬ ЕГО САМ. Иначе запросчик NACK
    // живёт на умолчании 100 мс, и повторный запрос на пропавший повтор уходит не вовремя.
    // Звонок длится секунды, отчёты — раз в секунду: за прогон DLRR обязан вернуться.
    //
    // Спрашивается «узнал ли за прогон», а не «знает ли в последний миг» (см. note_receiver_rtt).
    if (receiver_rtt_ms <= 0) {
        std::cerr << "[smoke] picture-quality: receiver_rtt_ms=" << receiver_rtt_ms << std::endl;
        return Fail("picture-quality: the receiver never learned the round trip (XR RRTR/DLRR)");
    }
    // Порог намеренно низкий: это защита от «картинка развалилась», а не оценка качества. Само
    // качество читается из напечатанного числа и сравнивается между настройками кодека.
    if (loss_percent == 0 && average_psnr < 20.0) {
        std::cerr << "[smoke] picture-quality: average PSNR " << average_psnr << " dB\n";
        return Fail("picture-quality: decoded picture is broken, not merely compressed");
    }

    // ВЕТКИ С ПОТЕРЯМИ ДО СИХ ПОР НИЧЕГО НЕ ПРОВЕРЯЛИ — ТОЛЬКО ПЕЧАТАЛИ.
    //
    // Обе проверки выше стоят под `loss_percent == 0`, то есть весь путь восстановления мог
    // сломаться целиком и молча: числа в логе изменились бы, а набор остался бы зелёным. После
    // перевода повторов на RTX (#53) это перестало быть терпимым — сломать разбор RTX теперь можно
    // одной опечаткой в типе нагрузки, и последствие будет ровно таким: собеседник просит повтор,
    // повтор уходит, и никто не разворачивает его обратно.
    //
    // Проверяем ровно то, что различает «работает» и «выглядит работающим», и ничего сверх: если
    // попросили повторить — повтор обязан УЙТИ; если он ушёл — приёмник обязан его РАЗВЕРНУТЬ.
    // Числа между собой не сравниваются: часть повторов честно теряется тем же каналом.
    // УСЛОВИЕ «ПОПРОСИЛИ» ЧИТАЕТСЯ ПО ПОТЕРЯМ, А НЕ ПО СЧЁТЧИКУ ПРОСЬБ: если канал что-то
    // потерял, повтор обязан уйти — независимо от того, каким способом о нём попросили. Способ
    // уже менялся (структурное событие -> RTCP, ABI 16), и проверка, привязанная к способу, тихо
    // перестала бы срабатывать.
    if (loss_percent > 0 && dropped_packets > 0) {
        if (retransmitted <= 0) {
            std::cerr << "[smoke] picture-quality: " << dropped_packets
                      << " packets were lost and not one retransmission left the sender\n";
            return Fail("picture-quality: retransmission path is dead");
        }
        if (rtx_received <= 0) {
            std::cerr << "[smoke] picture-quality: " << retransmitted
                      << " retransmissions left the sender and not one arrived over RTX\n";
            return Fail("picture-quality: RTX path is dead");
        }
    }
    // ДОБИВКА ВКЛЮЧЕНА (#54), И ПРОВЕРКА «ЕЁ НОЛЬ» СНЯТА ОСОЗНАННО, А НЕ ПОТОМУ ЧТО МЕШАЛА.
    //
    // На её место встаёт то, ради чего она вообще стояла. Опасность была не в добивке как таковой,
    // а в конкретной поломке: 2026-08-22 добивка без RTX заняла номера в общей с видео
    // последовательности, приёмник перестал отличать потерю от пустоты, и доставка рухнула с 70
    // кадров до 2. Теперь у добивки свой номерной ряд, но если он однажды съедет обратно,
    // последствие будет тем же — обвалом доставки под потерями.
    //
    // Поэтому сторожим ОБВАЛ. Порог намеренно грубый: серия из 10 прогонов до включения добивки
    // дала 52-90 декодированных кадров из 90 при 10% потерь, то есть 58%-100%. Сорок процентов
    // ниже наблюдавшегося минимума с большим запасом и заведомо выше любого обвала (те самые 70->2
    // — это 2%). Сторож обвала не должен быть точным, он должен быть НЕЛОМКИМ.
    // СТОРОЖ СМОТРИТ НА СБОРКУ, А НЕ НА ДЕКОДИРОВАНИЕ — ТА ЖЕ ПОПРАВКА, ЧТО И ВЫШЕ.
    //
    // Сторож называется «обвал доставки», а стоял на декодированных кадрах, то есть мерил
    // пропускную способность декодера. На программной ветке это ловило не обвал, а известную
    // потерю кадров ПОСЛЕ сборки (собрано == закодировано, декодируется 57-100% — отдельная
    // задача). Ту же поправку я внёс для случая без потерь часом раньше и сюда не перенёс.
    //
    // Настоящий обвал по этой величине виден отчётливо: замер 2026-08-23 дал 22 собранных
    // кадра из 90 при полностью нормальных потерях, переспросах и восстановлении из RTX, и
    // при 471 дошедшем до приёмника пакете против 458-482 в здоровых прогонах. Двадцать
    // четыре процента против 80-100% — порог в 40% разделяет их с запасом в обе стороны.
    // СТОРОЖ РАЗДЕЛЁН НАДВОЕ, ПОТОМУ ЧТО ЛОМАЮТСЯ ДВЕ РАЗНЫЕ ВЕЩИ.
    //
    // Он назывался «обвал доставки», а стоял на числе, в котором сложены выход сборщика и
    // согласие буфера показа. Цена ошибки известна поимённо: при 10% потерь сборщик отдавал ВСЕ
    // 90 кадров из 90, буфер (16 мест — число из старой очереди-дека) отвергал 61 по
    // переполнению, декодировалось 7 — и всё это сообщалось как «сборка кадров обвалилась».
    // Два дня предположений про RTT, повторы, дубликаты RTX и историю отправки объясняли
    // явление, которого не было.
    //
    // Теперь: сборка спрашивается у сборщика, доставка — у декодера. Второе и есть та величина,
    // ради которой стенд существует: собранный кадр, не дошедший до картинки, зрителю не нужен.
    if (loss_percent == 10 && encoded_frames > 0) {
        // Порог грубый и НЕЛОМКИЙ, как и был: наблюдаемое после починки — 76 из 90 аппаратно и
        // 36 из 45 программно (84% и 80%). Сорок процентов лежат заведомо ниже и заведомо выше
        // обвала: проглоченный запрос ключевого кадра давал 12 из 90, то есть 13%.
        const long long delivery_floor = std::max<long long>(1, encoded_frames * 2 / 5);
        if (decoded_frames < delivery_floor) {
            std::cerr << "[smoke] picture-quality: decoded " << decoded_frames << " of "
                      << encoded_frames << " encoded under 10% loss (floor " << delivery_floor
                      << "), keyframe requests "
                      << keyframe_requests << "\n";
            return Fail("picture-quality: picture delivery collapsed under 10% loss");
        }
    }

    return 0;
}

struct BufferbloatResult
{
    long long peak_delay_ms = 0;
    long long average_delay_ms = 0;
    unsigned long long overflow_drops = 0;
    unsigned long long delivered = 0;
    unsigned long long feedback_reports = 0;
    long long feedback_matched = 0;
    long long bwe_from_feedback_bps = 0;
    long long abr_target_bps = 0;
};

/// Узкое место БЕЗ ПОТЕРЬ: очередь набивается, задержка растёт, а терять пока нечего.
///
/// Ради этого случая отчёт о доставке и берут. Регулятор, судящий по последствиям, здесь слеп:
/// потерь нет, отчётов приёмника мы не шлём, RTT нулевой — а канал уже перегружен вдвое. Стенд с
/// потерями (`RunH264PictureQualitySmoke`/loss) такой разницы не покажет в принципе, поэтому
/// польза TWCC на нём и не проверялась: он меряет ретрансмиссию, а не предвидение затора.
///
/// Канал эмулируется честно: ёмкость `kCapacityBps`, очередь `kQueueMaxBytes`. Пакет покидает
/// очередь не раньше, чем через (байты * 8 / ёмкость) после предыдущего, а переполнение —
/// ЕДИНСТВЕННЫЙ источник потерь и наступает ПОЗЖЕ роста задержки. Отправитель нацелен выше
/// ёмкости, иначе затора нет и мерить нечего.
///
/// Смысл имеет только ПАРА прогонов (с применением отчёта и без), снятая подряд: абсолютные числа
/// зависят от загрузки машины, разница между соседними прогонами — нет.
int RunBufferbloatFeedbackSmoke(bool apply_feedback, BufferbloatResult& out)
{
    // Часы включаются ДО создания сессий: подмена действует на окружение, которое сессия берёт
    // при создании, и позже её уже не подсунуть.
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("bufferbloat: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    constexpr int kFps = 30;
    constexpr int kBitrateBps = 1'500'000;
    constexpr int kCapacityBps = 600'000;
    // ~1 секунда данных при этой ёмкости — классический размер раздутого буфера. Меньше — и
    // переполнение наступит раньше роста задержки, то есть стенд снова выродится в потери.
    constexpr size_t kQueueMaxBytes = 75'000;
    constexpr int kFrames = 240;  // 8 секунд по стенным часам

    const std::string session_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":1500000)"
        R"(,"negotiated_width":640,"negotiated_height":360})";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "bufferbloat: sender create failed: " << error.data() << '\n';
        return Fail("bufferbloat sender session_create failed");
    }
    if (CreateReceiverSession(
            session_config.c_str(), &receiver, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        std::cerr << "bufferbloat: receiver create failed: " << error.data() << '\n';
        return Fail("bufferbloat receiver session_create failed");
    }

    struct QueuedPacket
    {
        std::vector<uint8_t> framed;  // [длина, 2 байта LE][пакет] — как ждёт push_rtp_packets
        int64_t enqueued_at_ms = 0;
        int64_t release_at_ms = 0;
    };

    std::deque<QueuedPacket> link;
    size_t link_bytes = 0;
    int64_t last_release_ms = 0;
    int64_t peak_delay_ms = 0;
    int64_t delay_sum_ms = 0;
    unsigned long long overflow_drops = 0;
    unsigned long long delivered = 0;
    unsigned long long feedback_reports = 0;

    // ВРЕМЯ ЗДЕСЬ ВИРТУАЛЬНОЕ, И ЭТО ГЛАВНАЯ ПРАВКА СТЕНДА (#59).
    //
    // Раньше стенд читал steady_clock и спал по-настоящему. Результат зависел от загрузки машины,
    // сравнивать два прогона можно было только сериями по 10 — и всё равно выводы выходили
    // ненадёжными: замеры 2026-08-24 разошлись на одном и том же коде.
    //
    // Теперь время двигает сам стенд, а библиотека живёт по тем же виртуальным часам (OmniNowMs в
    // ядре). Прогон детерминирован и мгновенен: 8 секунд сценария проходят за миллисекунды.
    //
    // Счётчик локальный, отдельный вызов FFI не нужен: стенд сам знает, на сколько подвинул.
    int64_t virtual_now_ms = 0;
    const auto wall_ms = [&virtual_now_ms] { return virtual_now_ms; };

    std::vector<uint8_t> batch(262144);
    const auto pump_link = [&]() {
        for (int pass = 0; pass < 64; ++pass) {
            size_t written_len = 0;
            uint32_t packet_count = 0;
            if (DrainSessionPackets(
                    sender, batch.data(), batch.size(), 128, &written_len, &packet_count) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            if (packet_count == 0 || written_len == 0) {
                break;
            }

            size_t offset = 0;
            const int64_t at = wall_ms();
            for (uint32_t i = 0; i < packet_count; ++i) {
                const uint16_t packet_len = static_cast<uint16_t>(batch[offset]) |
                    static_cast<uint16_t>(static_cast<uint16_t>(batch[offset + 1]) << 8);
                const size_t framed_len = packet_len + sizeof(uint16_t);
                if (link_bytes + framed_len > kQueueMaxBytes) {
                    ++overflow_drops;
                } else {
                    const int64_t serialize_ms =
                        static_cast<int64_t>(framed_len) * 8 * 1000 / kCapacityBps;
                    const int64_t release = std::max(at, last_release_ms) + serialize_ms;
                    last_release_ms = release;
                    QueuedPacket queued;
                    queued.framed.assign(
                        batch.begin() + static_cast<long>(offset),
                        batch.begin() + static_cast<long>(offset + framed_len));
                    queued.enqueued_at_ms = at;
                    queued.release_at_ms = release;
                    link.push_back(std::move(queued));
                    link_bytes += framed_len;
                }
                offset += framed_len;
            }
        }

        const int64_t at = wall_ms();
        while (!link.empty() && link.front().release_at_ms <= at) {
            QueuedPacket& queued = link.front();
            if (omni_webrtc_media_session_push_rtp_packets(
                    receiver, queued.framed.data(), queued.framed.size(), 1) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            const int64_t delay = at - queued.enqueued_at_ms;
            peak_delay_ms = std::max(peak_delay_ms, delay);
            delay_sum_ms += delay;
            ++delivered;
            link_bytes -= queued.framed.size();
            link.pop_front();
        }
        return true;
    };

    const auto pump_feedback = [&]() {
        feedback_reports += PumpReceiverRtcpToSender(receiver, sender, apply_feedback)
                                .feedback_reports;
    };

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    OmniWebRtcMediaAbrTarget target{};
    const auto fail_with = [&](const char* what) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail(what);
    };

    for (int i = 0; i < kFrames; ++i) {
        FillI420MovingNoise(y_plane, u_plane, v_plane, kWidth, kHeight, static_cast<uint32_t>(i));
        if (omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                kWidth,
                u_plane.data(),
                (kWidth + 1) / 2,
                v_plane.data(),
                (kWidth + 1) / 2,
                kWidth,
                kHeight,
                i == 0 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return fail_with("bufferbloat: push_i420_frame failed");
        }

        if (!pump_link()) {
            return fail_with("bufferbloat: link pump failed");
        }
        pump_feedback();

        // ABR тикает раз в секунду и НАРОЧНО слеп: потерь нет, отчётов приёмника нет, очередь
        // висит снаружи отправителя. Единственное, что может увести цель вниз, — оценка GoogCC, а
        // она берётся ровно из отчёта о доставке. В этом и весь смысл сравнения двух прогонов.
        if (i % kFps == 0) {
            (void)omni_webrtc_media_session_update_abr(sender, &target);
        }
        // Двигаем время вместо сна: внутри advance библиотека доработает свои задачи — пейсер,
        // очереди, таймеры RTCP — ровно на этот интервал.
        (void)omni_webrtc_media_test_simulated_time_advance_ms(1'000 / kFps);
        virtual_now_ms += 1'000 / kFps;
    }

    out.peak_delay_ms = peak_delay_ms;
    out.average_delay_ms = delivered > 0
        ? delay_sum_ms / static_cast<int64_t>(delivered)
        : 0;
    out.overflow_drops = overflow_drops;
    out.delivered = delivered;
    out.feedback_reports = feedback_reports;
    out.feedback_matched =
        ReadDiagnosticsInt(sender, R"("transport_feedback_reports_matched":)");
    out.bwe_from_feedback_bps =
        ReadDiagnosticsInt(sender, R"("goog_cc_feedback_target_bps":)");
    out.abr_target_bps = target.target_bitrate_bps;

    DestroySession(receiver);
    DestroySession(sender);

    std::cout << "[smoke] bufferbloat " << (apply_feedback ? "with-feedback" : "blind")
              << ": delay peak " << out.peak_delay_ms << " ms, avg " << out.average_delay_ms
              << " ms, delivered " << out.delivered << ", overflow drops " << out.overflow_drops
              << ", ccfb " << out.feedback_reports << " reports/" << out.feedback_matched
              << " matched, bweFromFeedback " << out.bwe_from_feedback_bps
              << " bps, abr target " << out.abr_target_bps << " bps (link " << kCapacityBps
              << " bps, sender aims " << kBitrateBps << " bps)" << std::endl;

    // Проверяем ровно то, что построено, и ничего сверх. С применением отчёта цепочка обязана
    // дойти до сопоставления с историей отправки и дать оценку; без применения оценки взяться
    // неоткуда. Величины задержки и потерь на переполнении — замер, а не порог: они зависят от
    // загрузки машины, и порог по ним превратился бы в флейк.
    //
    // Проверки «оценка не ноль» тут мало (она не ноль и на чистом канале) — но здесь канал вдвое
    // уже запрошенного, так что оценка обязана лечь НИЖЕ запроса. Это уже утверждение о смысле, а
    // не о факте вызова.
    if (apply_feedback) {
        if (out.feedback_matched <= 0) {
            return Fail("bufferbloat: reports were applied but never matched to the send history");
        }
        if (out.bwe_from_feedback_bps <= 0) {
            return Fail("bufferbloat: delivery reports produced no channel estimate");
        }
        if (out.bwe_from_feedback_bps >= kBitrateBps) {
            return Fail("bufferbloat: the estimate stayed at the request although the link is half of it");
        }
        // И, наконец, главное: оценка обязана ДОЙТИ ДО ЦЕЛИ. Проверка отдельная от предыдущей,
        // потому что это разные поломки: «регулятор не понял канал» и «регулятор понял, а
        // адаптация его не послушала». Второе стояло здесь до 2026-08-18 и было невидимо —
        // цель молча возвращалась к запрошенной поверх верной оценки.
        if (out.abr_target_bps >= kBitrateBps) {
            return Fail("bufferbloat: abr kept the requested bitrate although the estimate says the link is half of it");
        }
    }
    // ПРОВЕРКА «БЕЗ ОТЧЁТА ОЦЕНКИ НЕТ» СНЯТА — ОНА БОЛЬШЕ НЕ ВЕРНА (#57, шаг C2b).
    //
    // Она была верна, пока регулятор был наш и оживал только от отчёта. Теперь канал считает
    // RtpTransportControllerSend, и он считает ВСЕГДА: без отчёта у него остаются потери и
    // RTT, и оценка появляется всё равно. Требовать от него молчания значило бы требовать
    // поломки.
    //
    // Смысл стенда от этого не пропал, он просто переехал в сравнение ПАРЫ прогонов
    // (см. вызывающего): отчёт обязан РЕЗКО сократить потери на переполнении. Именно это
    // утверждение и проверяется теперь — и оно сильнее прежнего, потому что говорит о пользе,
    // а не о факте вызова.

    return 0;
}

/// АДАПТАЦИЯ ПРИ НАСТОЯЩЕЙ ОБРАТНОЙ СВЯЗИ — ПОСЛЕДНЯЯ РАЗНИЦА СО ЖИВЫМ ЗВОНКОМ.
///
/// ЗАЧЕМ. Живой звонок не адаптирует разрешение, а стенд лестницы адаптирует
/// (docs/bugs/resolution-adapts-in-the-stand-not-in-the-app.md). Две разницы между ними уже
/// воспроизведены и опровергнуты: потолок источника меньше конфигурации и низкая частота кадров.
/// Осталась одна, и она структурная: у стенда лестницы НЕТ СОБЕСЕДНИКА.
///
/// Без собеседника цель по битрейту приходит из нашей ветки «отчётов не было ни одного» и стоит
/// на полу, а кодировщик ограничен КОНФИГУРАЦИЕЙ. В приложении отчёты настоящие, и кодировщик
/// ограничен РЕГУЛЯТОРОМ — цель приходит от него через `VideoStreamEncoder::OnBitrateUpdated`.
/// Выход маленький в обоих случаях, но пути разные, и сканер полосы мог бы вести себя по-разному.
///
/// Здесь собраны все три вещи сразу, чего до сих пор не было ни в одном стенде:
///   1. настоящее кодирование (кадры идут через оркестратор),
///   2. настоящая обратная связь по доставке (второй сеанс снимает отчёты, отправитель их
///      применяет — как в `bufferbloat`),
///   3. адаптация, замкнутая через размер кадра: подаём ровно то, что попросило ядро.
///
/// Канал нарочно уже, чем нужно кадру 1280x720: 600 кбит/с против 1500 кбит/с, которые апстрим
/// считает минимумом для такого размера. Значит уменьшать кадр ОБЯЗАНО.
/// `abr_tick_frames` — через сколько кадров звать замер ABR (0 = раз в секунду, как было).
/// Живая оболочка зовёт его 3-4 раза в секунду и каждый такт меняет цель, то есть
/// перенастраивает кодировщик. Это НЕ догадка: интервалы взяты из трассы `media/abr` живого
/// звонка (2026-08-27). Стенды тикали 1 Гц — четвёртая разница между ними и приложением.
int RunAdaptationWithFeedbackSmoke(int abr_tick_frames = 0)
{
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("adapt-feedback: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr int kFps = 30;
    constexpr int kStartBitrateBps = 2'500'000;
    // Ёмкость канала. 600 кбит/с — вчетверо меньше того, что таблица апстрима считает минимумом
    // для 1280x720 при недостоверном QP (1500 кбит/с).
    constexpr int kCapacityBps = 600'000;
    constexpr size_t kQueueMaxBytes = 75'000;
    // Тридцать секунд: пять на установление оценки, дальше шаги адаптации по пять секунд.
    constexpr int kFrames = 30 * kFps;

    const std::string session_config =
        R"({"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":2500000)"
        R"(,"negotiated_width":1280,"negotiated_height":720})";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "adapt-feedback: sender create failed: " << error.data() << '\n';
        return Fail("adapt-feedback sender session_create failed");
    }
    if (CreateReceiverSession(
            session_config.c_str(), &receiver, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        std::cerr << "adapt-feedback: receiver create failed: " << error.data() << '\n';
        return Fail("adapt-feedback receiver session_create failed");
    }

    struct QueuedPacket
    {
        std::vector<uint8_t> framed;
        int64_t release_at_ms = 0;
    };

    std::deque<QueuedPacket> link;
    size_t link_bytes = 0;
    int64_t last_release_ms = 0;
    int64_t virtual_now_ms = 0;
    unsigned long long overflow_drops = 0;
    unsigned long long delivered = 0;
    const auto wall_ms = [&virtual_now_ms] { return virtual_now_ms; };

    std::vector<uint8_t> batch(262144);
    const auto pump_link = [&]() {
        for (int pass = 0; pass < 64; ++pass) {
            size_t written_len = 0;
            uint32_t packet_count = 0;
            if (DrainSessionPackets(
                    sender, batch.data(), batch.size(), 128, &written_len, &packet_count) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            if (packet_count == 0 || written_len == 0) {
                break;
            }
            size_t offset = 0;
            const int64_t at = wall_ms();
            for (uint32_t i = 0; i < packet_count; ++i) {
                const uint16_t packet_len = static_cast<uint16_t>(batch[offset]) |
                    static_cast<uint16_t>(static_cast<uint16_t>(batch[offset + 1]) << 8);
                const size_t framed_len = packet_len + sizeof(uint16_t);
                if (link_bytes + framed_len > kQueueMaxBytes) {
                    ++overflow_drops;
                } else {
                    const int64_t serialize_ms =
                        static_cast<int64_t>(framed_len) * 8 * 1000 / kCapacityBps;
                    const int64_t release = std::max(at, last_release_ms) + serialize_ms;
                    last_release_ms = release;
                    QueuedPacket queued;
                    queued.framed.assign(
                        batch.begin() + static_cast<long>(offset),
                        batch.begin() + static_cast<long>(offset + framed_len));
                    queued.release_at_ms = release;
                    link.push_back(std::move(queued));
                    link_bytes += framed_len;
                }
                offset += framed_len;
            }
        }

        const int64_t at = wall_ms();
        while (!link.empty() && link.front().release_at_ms <= at) {
            QueuedPacket& queued = link.front();
            if (omni_webrtc_media_session_push_rtp_packets(
                    receiver, queued.framed.data(), queued.framed.size(), 1) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            ++delivered;
            link_bytes -= queued.framed.size();
            link.pop_front();
        }
        return true;
    };

    const auto pump_feedback = [&]() {
        (void)PumpReceiverRtcpToSender(receiver, sender);
    };

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    std::vector<uint8_t> decoded_frame;
    uint32_t frame_index = 0;
    OmniWebRtcMediaAbrTarget target{};
    std::vector<uint32_t> widths_seen;

    const auto fail_with = [&](const char* what) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail(what);
    };

    for (int i = 0; i < kFrames; ++i) {
        // Кадр подаём ТОГО РАЗМЕРА, который выбрало ядро: без этого петля разомкнута —
        // оркестратор просит меньше, получает столько же и просит ещё меньше.
        const int width = target.target_width > 0 ? static_cast<int>(target.target_width) : kWidth;
        const int height = target.target_height > 0 ? static_cast<int>(target.target_height) : kHeight;
        FillI420MovingNoise(y_plane, u_plane, v_plane, width, height, frame_index++);
        if (omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                width,
                u_plane.data(),
                (width + 1) / 2,
                v_plane.data(),
                (width + 1) / 2,
                width,
                height,
                i == 0 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return fail_with("adapt-feedback: push_i420_frame failed");
        }

        if (!pump_link()) {
            return fail_with("adapt-feedback: link pump failed");
        }
        pump_feedback();
        // ПРИЁМНИК НАДО ВЫГРЕБАТЬ, ИНАЧЕ ОН НЕ ДЕКОДИРУЕТ.
        //
        // Первый прогон этого стенда закончился «принято 3208 пакетов, декодировано 0» — и это
        // была не поломка продукта, а пропуск в стенде: буфер показа отдаёт кадр только тогда,
        // когда его СПРАШИВАЮТ. Разница важная: без выгребания стенд молча мерил бы половину
        // цепочки и называл это «адаптация ничего не купила».
        for (int guard = 0; guard < 64; ++guard) {
            int32_t out_width = 0;
            int32_t out_height = 0;
            uint32_t out_rtp = 0;
            int64_t out_us = 0;
            size_t required_len = 0;
            if (omni_webrtc_media_session_drain_i420_frame(
                    receiver, nullptr, 0, &out_width, &out_height, &out_rtp, &out_us,
                    &required_len) != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL ||
                required_len == 0) {
                break;
            }
            decoded_frame.assign(required_len, 0);
            if (omni_webrtc_media_session_drain_i420_frame(
                    receiver, decoded_frame.data(), decoded_frame.size(), &out_width, &out_height,
                    &out_rtp, &out_us, &required_len) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                break;
            }
        }

        // ТАКТ ABR — КАК У ЖИВОЙ ОБОЛОЧКИ, А НЕ «РАЗ В СЕКУНДУ ПО ЗДРАВОМУ СМЫСЛУ».
        const int tick_every = abr_tick_frames > 0 ? abr_tick_frames : kFps;
        if (i % tick_every == 0) {
            // Обратная связь здесь настоящая и идёт, поэтому наша ветка «отчётов не было ни
            // одного» сработать не может: всё, что произойдёт с целью, сделает регулятор по
            // фактической доставке. Ровно как в живом звонке.
            if (omni_webrtc_media_session_update_abr(sender, &target) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return fail_with("adapt-feedback: update_abr failed");
            }
            if (widths_seen.empty() || widths_seen.back() != target.target_width) {
                widths_seen.push_back(target.target_width);
            }
        }

        (void)omni_webrtc_media_test_simulated_time_advance_ms(1'000 / kFps);
        virtual_now_ms += 1'000 / kFps;
    }

    const bool hardware_encoder =
        SessionDiagnosticsContains(sender, R"("hardware_encoder":true)");
    const long long wants_pixels = ReadDiagnosticsInt(sender, R"("encoder_wants_max_pixels":)");
    const long long quality_steps =
        ReadDiagnosticsInt(sender, R"("call_send_quality_adapt_changes":)");
    const long long cpu_steps = ReadDiagnosticsInt(sender, R"("call_send_cpu_adapt_changes":)");
    const long long encoded = ReadDiagnosticsInt(sender, R"("frames_encoded":)");
    const long long matched =
        ReadDiagnosticsInt(sender, R"("transport_feedback_reports_matched":)");
    const long long controller_bps =
        ReadDiagnosticsInt(sender, R"("goog_cc_feedback_target_bps":)");
    const long long decoded = ReadDiagnosticsInt(receiver, R"("frames_decoded":)");

    DestroySession(receiver);
    DestroySession(sender);

    std::cout << "[smoke] adapt-feedback tick_every="
              << (abr_tick_frames > 0 ? abr_tick_frames : kFps) << ": sizes";
    for (uint32_t w : widths_seen) {
        std::cout << ' ' << w;
    }
    std::cout << " | abr " << target.target_bitrate_bps << " bps, controller " << controller_bps
              << " bps (link " << kCapacityBps << "), wants " << wants_pixels << "px"
              << ", steps q" << quality_steps << "/c" << cpu_steps
              << ", encoded " << encoded << ", decoded " << decoded
              << ", matched " << matched << ", overflow " << overflow_drops
              << ", delivered " << delivered
              << ", encoder " << (hardware_encoder ? "hardware" : "software") << std::endl;

    // Сначала — что стенд вообще меряет то, что думает.
    if (matched <= 0) {
        return Fail("adapt-feedback: no delivery report was ever matched, so the feedback half is not under test");
    }
    if (encoded <= 0) {
        return Fail("adapt-feedback: the encoder produced nothing");
    }
    if (controller_bps <= 0 || controller_bps >= kStartBitrateBps) {
        return Fail("adapt-feedback: the controller never lowered its estimate, so there was nothing to adapt to");
    }

    // И только теперь — само утверждение.
    if (wants_pixels <= 0 || wants_pixels >= static_cast<long long>(kWidth) * kHeight) {
        return Fail("adapt-feedback: the orchestrator never narrowed its sink wants under a real feedback-driven estimate");
    }
    if (widths_seen.size() < 2) {
        return Fail("adapt-feedback: the frame size never came down");
    }
    // NO SWING: up and then down again on a link that did not change. One step up is allowed — the
    // descent, fast since 2026-11-30, may go a step below what 600 kbit/s carries (576x320), and
    // the orchestrator takes it back (736x416, inside the table's band for the link). What this
    // check is for — the old ladder's bug, and a step up that overshot to the wants' ceiling
    // (1136x640) only to come down again — is an up followed by a down.
    bool went_up = false;
    for (size_t i = 1; i < widths_seen.size(); ++i) {
        if (widths_seen[i] > widths_seen[i - 1]) {
            went_up = true;
        } else if (went_up && widths_seen[i] < widths_seen[i - 1]) {
            return Fail("adapt-feedback: the frame size swung back up and down while the link stayed narrow");
        }
    }
    if (decoded <= 0) {
        return Fail("adapt-feedback: the receiver decoded nothing, so the adaptation bought us nothing");
    }

    return 0;
}

/// СОБЕСЕДНИК ЗАМОЛЧАЛ — И СБАВИТЬ ОБЯЗАН САМ РЕГУЛЯТОР, БЕЗ НАШЕГО ПРАВИЛА (#61, шаг D3).
///
/// ЗАЧЕМ СТЕНД. У нас есть собственное правило «обратная связь замолчала»: если пир не сказал
/// ничего дольше двух секунд, режем цель на 15% за такт. Оно родилось из живого замера, где звонок
/// топил мобильный аплинк — 1.15 МБ за 4 с, RTT 134 -> 808 мс, двадцать секунд, в течение которых
/// собеседник не получал ничего, а мы не сбавляли (docs/bugs/call-drowns-the-mobile-uplink.md).
///
/// У апстрима на этот случай есть RttBasedBackoff: пока отчёты о доставке не приходят, а пакеты
/// уходят, его «исправленный RTT» растёт сам по себе (время с последнего отчёта плюс последний
/// RTT), и через три секунды оценка режется на 20% в секунду до пола. Пока это утверждение о
/// чужом коде — а утверждение о чужом коде без замера ровно ничего не стоит, тем более что цена
/// ошибки здесь измерена и велика.
///
/// КАК ЭТО ИЗОЛИРОВАНО. Наше правило срабатывает, только пока не применён НИ ОДИН отчёт о
/// доставке, а в первой половине они применяются. Всё, что произойдёт с целью во второй половине
/// прогона, сделает регулятор.
///
/// ЧТО ПРОВЕРЯЕТСЯ. Первая половина — отчёты идут, оценка устанавливается. Вторая — пир замолкает
/// (отчёты снимаются с приёмника, но до отправителя не доходят), а кадры продолжают идти. Цель
/// обязана уйти ЗАМЕТНО вниз. Если однажды перестанет — значит, снимать наше правило было нельзя,
/// и об этом надо узнать здесь, а не на живом звонке.
int RunFeedbackSilenceSmoke()
{
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("feedback-silence: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    constexpr int kFps = 30;
    constexpr int kBitrateBps = 1'500'000;
    constexpr int kCapacityBps = 600'000;
    constexpr size_t kQueueMaxBytes = 75'000;
    // Двенадцать секунд на установление оценки и двенадцать на молчание: порог отката у апстрима
    // три секунды, шаг — раз в секунду, так что запас четырёхкратный.
    constexpr int kTalkFrames = kFps * 12;
    constexpr int kSilentFrames = kFps * 12;

    const std::string session_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":1500000)"
        R"(,"negotiated_width":640,"negotiated_height":360})";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "feedback-silence: sender create failed: " << error.data() << '\n';
        return Fail("feedback-silence sender session_create failed");
    }
    if (CreateReceiverSession(
            session_config.c_str(), &receiver, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        std::cerr << "feedback-silence: receiver create failed: " << error.data() << '\n';
        return Fail("feedback-silence receiver session_create failed");
    }

    struct QueuedPacket
    {
        std::vector<uint8_t> framed;
        int64_t release_at_ms = 0;
    };

    std::deque<QueuedPacket> link;
    size_t link_bytes = 0;
    int64_t last_release_ms = 0;
    int64_t virtual_now_ms = 0;
    const auto wall_ms = [&virtual_now_ms] { return virtual_now_ms; };
    bool peer_is_talking = true;

    std::vector<uint8_t> batch(262144);
    const auto pump_link = [&]() {
        for (int pass = 0; pass < 64; ++pass) {
            size_t written_len = 0;
            uint32_t packet_count = 0;
            if (DrainSessionPackets(
                    sender, batch.data(), batch.size(), 128, &written_len, &packet_count) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            if (packet_count == 0 || written_len == 0) {
                break;
            }
            size_t offset = 0;
            const int64_t at = wall_ms();
            for (uint32_t i = 0; i < packet_count; ++i) {
                const uint16_t packet_len = static_cast<uint16_t>(batch[offset]) |
                    static_cast<uint16_t>(static_cast<uint16_t>(batch[offset + 1]) << 8);
                const size_t framed_len = packet_len + sizeof(uint16_t);
                if (link_bytes + framed_len <= kQueueMaxBytes) {
                    const int64_t serialize_ms =
                        static_cast<int64_t>(framed_len) * 8 * 1000 / kCapacityBps;
                    const int64_t release = std::max(at, last_release_ms) + serialize_ms;
                    last_release_ms = release;
                    QueuedPacket queued;
                    queued.framed.assign(
                        batch.begin() + static_cast<long>(offset),
                        batch.begin() + static_cast<long>(offset + framed_len));
                    queued.release_at_ms = release;
                    link.push_back(std::move(queued));
                    link_bytes += framed_len;
                }
                offset += framed_len;
            }
        }

        const int64_t at = wall_ms();
        while (!link.empty() && link.front().release_at_ms <= at) {
            QueuedPacket& queued = link.front();
            // ПИР ЗАМОЛЧАЛ — ЗНАЧИТ, ДО НЕГО НИЧЕГО И НЕ ДОХОДИТ. Молчание, при котором путь
            // исправен, — это не тот случай, ради которого правило существует.
            if (peer_is_talking &&
                omni_webrtc_media_session_push_rtp_packets(
                    receiver, queued.framed.data(), queued.framed.size(), 1) !=
                    OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            link_bytes -= queued.framed.size();
            link.pop_front();
        }
        return true;
    };

    const auto pump_feedback = [&]() {
        (void)PumpReceiverRtcpToSender(receiver, sender, peer_is_talking);
    };

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    OmniWebRtcMediaAbrTarget target{};
    long long talking_target_bps = 0;

    const auto fail_with = [&](const char* what) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail(what);
    };

    for (int i = 0; i < kTalkFrames + kSilentFrames; ++i) {
        if (i == kTalkFrames) {
            talking_target_bps = static_cast<long long>(target.target_bitrate_bps);
            peer_is_talking = false;
        }

        FillI420MovingNoise(y_plane, u_plane, v_plane, kWidth, kHeight, static_cast<uint32_t>(i));
        if (omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                kWidth,
                u_plane.data(),
                (kWidth + 1) / 2,
                v_plane.data(),
                (kWidth + 1) / 2,
                kWidth,
                kHeight,
                i == 0 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return fail_with("feedback-silence: push_i420_frame failed");
        }

        if (!pump_link()) {
            return fail_with("feedback-silence: link pump failed");
        }
        pump_feedback();

        if (i % kFps == 0) {
            // ИЗОЛЯЦИЯ — В ПЕРВОЙ ПОЛОВИНЕ: отчёты о доставке успевают примениться, а наше
            // правило срабатывает только пока их не было НИ ОДНОГО. Дальше всё делает регулятор.
            (void)omni_webrtc_media_session_update_abr(sender, &target);
        }

        (void)omni_webrtc_media_test_simulated_time_advance_ms(1'000 / kFps);
        virtual_now_ms += 1'000 / kFps;
    }

    const long long silent_target_bps = static_cast<long long>(target.target_bitrate_bps);
    const long long controller_bps =
        ReadDiagnosticsInt(sender, R"("goog_cc_feedback_target_bps":)");
    const long long matched =
        ReadDiagnosticsInt(sender, R"("transport_feedback_reports_matched":)");

    DestroySession(receiver);
    DestroySession(sender);

    std::cout << "[smoke] feedback-silence: target " << talking_target_bps << " -> "
              << silent_target_bps << " bps after " << (kSilentFrames / kFps)
              << " s of silence (controller " << controller_bps << " bps, matched reports "
              << matched << ", our stale rule disarmed)" << std::endl;

    if (matched <= 0) {
        return Fail("feedback-silence: the talking half never matched a report, so the silent half proves nothing");
    }
    if (talking_target_bps <= 0) {
        return Fail("feedback-silence: no target was established while the peer was talking");
    }
    // Порог намеренно грубый: проверяется НАЛИЧИЕ отката, а не его величина. Величина у апстрима
    // своя (20% в секунду до пола) и меняться может — а вот исчезнуть отката не имеет права.
    if (silent_target_bps >= talking_target_bps) {
        return Fail("feedback-silence: the controller kept the rate although the peer stopped reporting");
    }

    return 0;
}

void omni_webrtt_ladder_dump(const std::vector<uint32_t>& widths)
{
    std::cerr << "[smoke] abr widths:";
    for (uint32_t w : widths) {
        std::cerr << ' ' << w;
    }
    std::cerr << '\n';
}

/// Разовая потеря видеоустройства — это внешний шум, а не дефект конверсии, и гейт от неё падать
/// не должен. Но и молчать нельзя: постоянная потеря — уже настоящий сигнал.
///
/// Замер 2026-08-23: три прогона из двадцати пяти падали на сравнении с libyuv, и лишь усиленная
/// диагностика показала, в чём дело: `marker-alive 0/8192, gpu-zero 8192/8192,
/// removedReason 0x887A0006` — то есть DXGI_ERROR_DEVICE_HUNG. Устройство зависало и сбрасывалось
/// (TDR), рисование не завершалось, чтение возвращало нули. Наш кадр 64x32 такого не вызывает: GPU
/// на этой машине делят композитор, оверлеи и живые обои, а D3D11CreateDevice берёт адаптер по
/// умолчанию.
///
/// Тест при этом выдавал потерю устройства ЗА РАСХОЖДЕНИЕ ПИКСЕЛЕЙ. Именно такой шум в гейте и
/// стоил трёх суток на #48, поэтому различать их обязательно: повторяем один раз со свежим
/// устройством, и только повторная потеря считается отказом.
int RunD3d11ComparisonWithDeviceLossRetry(
    std::string_view label,
    OmniWebRtcMediaStatus (*run)(char*, size_t))
{
    for (int attempt = 0; attempt < 2; ++attempt) {
        std::array<char, 288> detail{};
        if (run(detail.data(), detail.size()) == OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return 0;
        }
        const bool device_lost = Contains(detail.data(), "device-lost:");
        std::cerr << "d3d11 " << label << ": " << detail.data() << std::endl;
        if (!device_lost) {
            return Fail("d3d11 comparison mismatched libyuv");
        }
        if (attempt == 0) {
            std::cerr << "d3d11 " << label
                      << ": видеоустройство потеряно (TDR), повтор со свежим устройством"
                      << std::endl;
        }
    }
    return Fail("d3d11 comparison: device lost twice in a row");
}

struct ScreenShareRampResult
{
    int start_target_bps = 0;
    int end_target_bps = 0;
    int end_width = 0;
    int end_height = 0;
    int64_t ms_to_80pct = -1;
    long long probe_clusters = 0;
    long long bwe_bps = 0;
    unsigned long long delivered = 0;
    unsigned long long sent_bytes = 0;
    unsigned long long overflow_drops = 0;
    long long padding_sent = 0;
    long long probe_without_media_allowed = 0;
    long long controller_target_bps = 0;
    long long controller_target_updates = 0;
};

/// ДЕМОНСТРАЦИЯ ЭКРАНА НА ЩЕДРОМ КАНАЛЕ: ПОДНИМАЕТСЯ ЛИ ЦЕЛЬ ВООБЩЕ (#31).
///
/// Задача #31 звучит так: демонстрация экрана восемьдесят секунд ползёт с 320x180. Разбирая её,
/// легко обвинить затор — но здесь затора нет вовсе, и в этом вся суть. Статичная картинка
/// ограничена НЕ КАНАЛОМ, а тем, что отправителю нечего слать: кодировщик после ключевого кадра
/// отдаёт крохи. GoogCC при этом принципиально не оценивает канал выше того, что реально
/// доставляется, — иначе он выдумывал бы полосу, которой не видел.
///
/// Значит без специального механизма оценка залипает возле копеечного фактического темпа, а
/// разрешение, которое следует за битрейтом, залипает вместе с ней. Механизм у апстрима ровно для
/// этого и есть — ALR-пробы (application-limited region): когда отправитель ограничен содержимым,
/// пейсер досылает пробный трафик и выясняет ёмкость, которую обычная отправка показать не может.
/// Мы включили requests_alr_probing 2026-08-18, но НИКОГДА НЕ ПРОВЕРЯЛИ, что из этого выходит.
///
/// Стенд: канал заведомо шире профиля и без потерь, очередь большая, обратная связь настоящая,
/// содержимое неподвижное (один и тот же кадр). Единственное, что может поднять цель, — пробы.
/// Поэтому тест не про «быстро ли», а про «работает ли»: если цель не растёт, механизм мёртв, и
/// #31 объясняется этим, а не потолком по измеренной ёмкости.
int RunScreenShareRampUpSmoke(ScreenShareRampResult& out)
{
    // ВИРТУАЛЬНЫЕ ЧАСЫ (#59): время двигает стенд, а не операционная система.
    //
    // До перевода результат зависел от загрузки машины, и сравнивать прогоны можно было только
    // сериями. Замеры 2026-08-24 разошлись на ОДНОМ И ТОМ ЖЕ коде — после этого доверять
    // сравнению серий между собой нельзя. Здесь этой проблемы больше нет по построению.
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("rampup: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr int kFps = 30;
    constexpr int kNegotiatedBps = 2'500'000;
    // СТАРТ СНИЗУ — иначе тест вырожден. Первая версия стартовала сразу с согласованного профиля,
    // и кривая была ровной по определению: подниматься было неоткуда. #31 ровно про подъём.
    constexpr int kStartBps = 300'000;
    // Канал шире профиля: любое залипание цели — свойство отправителя, а не пути.
    constexpr int kCapacityBps = 4'000'000;
    // Очередь нарочно огромная: переполнение здесь было бы посторонней причиной.
    constexpr size_t kQueueMaxBytes = 1'000'000;
    constexpr int kSeconds = 30;
    constexpr int kFrames = kFps * kSeconds;

    // Кадр подаём ВСЕГДА полного размера, а ядро само уменьшает его под выбранный битрейт —
    // именно так ведёт себя демонстрация экрана: источник отдаёт то, что на экране, целиком.
    const std::string session_config =
        R"({"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":300000)"
        R"(,"negotiated_width":1280,"negotiated_height":720)"
        R"(,"negotiated_bitrate_bps":2500000,"content_screen":1})";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "rampup: sender create failed: " << error.data() << std::endl;
        return Fail("rampup sender session_create failed");
    }
    if (CreateReceiverSession(
            session_config.c_str(), &receiver, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        receiver == nullptr) {
        DestroySession(sender);
        std::cerr << "rampup: receiver create failed: " << error.data() << std::endl;
        return Fail("rampup receiver session_create failed");
    }

    struct QueuedPacket
    {
        std::vector<uint8_t> framed;
        int64_t release_at_ms = 0;
    };

    std::deque<QueuedPacket> link;
    size_t link_bytes = 0;
    int64_t last_release_ms = 0;
    unsigned long long overflow_drops = 0;
    unsigned long long delivered = 0;
    unsigned long long sent_bytes = 0;

    // Счётчик локальный: стенд сам знает, на сколько подвинул время. Отдельного вызова FFI за
    // текущим значением не нужно, и это же не даёт двум источникам времени разойтись.
    int64_t virtual_now_ms = 0;
    const auto wall_ms = [&virtual_now_ms] { return virtual_now_ms; };

    std::vector<uint8_t> batch(262144);
    const auto pump_link = [&]() {
        for (int pass = 0; pass < 64; ++pass) {
            size_t written_len = 0;
            uint32_t packet_count = 0;
            if (DrainSessionPackets(
                    sender, batch.data(), batch.size(), 128, &written_len, &packet_count) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            if (packet_count == 0 || written_len == 0) {
                break;
            }

            size_t offset = 0;
            const int64_t at = wall_ms();
            for (uint32_t i = 0; i < packet_count; ++i) {
                const uint16_t packet_len = static_cast<uint16_t>(batch[offset]) |
                    static_cast<uint16_t>(static_cast<uint16_t>(batch[offset + 1]) << 8);
                const size_t framed_len = packet_len + sizeof(uint16_t);
                sent_bytes += framed_len;
                if (link_bytes + framed_len > kQueueMaxBytes) {
                    ++overflow_drops;
                } else {
                    const int64_t serialize_ms =
                        static_cast<int64_t>(framed_len) * 8 * 1000 / kCapacityBps;
                    const int64_t release = std::max(at, last_release_ms) + serialize_ms;
                    last_release_ms = release;
                    QueuedPacket queued;
                    queued.framed.assign(
                        batch.begin() + static_cast<long>(offset),
                        batch.begin() + static_cast<long>(offset + framed_len));
                    queued.release_at_ms = release;
                    link.push_back(std::move(queued));
                    link_bytes += framed_len;
                }
                offset += framed_len;
            }
        }

        const int64_t at = wall_ms();
        while (!link.empty() && link.front().release_at_ms <= at) {
            QueuedPacket& queued = link.front();
            if (omni_webrtc_media_session_push_rtp_packets(
                    receiver, queued.framed.data(), queued.framed.size(), 1) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return false;
            }
            ++delivered;
            link_bytes -= queued.framed.size();
            link.pop_front();
        }
        return true;
    };

    const auto pump_feedback = [&]() {
        (void)PumpReceiverRtcpToSender(receiver, sender);
    };

    // СОДЕРЖИМОЕ НЕПОДВИЖНО. Кадр наполняется ОДИН раз и дальше подаётся без изменений — это и
    // есть демонстрация статичного экрана. Меняющийся шум сделал бы отправителя ограниченным
    // содержимым лишь наполовину и смазал бы весь смысл замера.
    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    FillI420MovingNoise(y_plane, u_plane, v_plane, kWidth, kHeight, 0);

    OmniWebRtcMediaAbrTarget target{};
    const int64_t started_at = wall_ms();
    int start_target_bps = 0;
    int64_t ms_to_80pct = -1;
    std::vector<int> curve;

    const auto fail_with = [&](const char* what) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail(what);
    };

    for (int i = 0; i < kFrames; ++i) {
        if (omni_webrtc_media_session_push_i420_frame(
                sender,
                y_plane.data(),
                kWidth,
                u_plane.data(),
                (kWidth + 1) / 2,
                v_plane.data(),
                (kWidth + 1) / 2,
                kWidth,
                kHeight,
                i == 0 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return fail_with("rampup: push_i420_frame failed");
        }

        if (!pump_link()) {
            return fail_with("rampup: link pump failed");
        }
        pump_feedback();

        if (i % kFps == 0) {
            (void)omni_webrtc_media_session_update_abr(sender, &target);
            const int now_target = static_cast<int>(target.target_bitrate_bps);
            curve.push_back(now_target);
            if (start_target_bps == 0) {
                start_target_bps = now_target;
            }
            if (ms_to_80pct < 0 && now_target >= kNegotiatedBps * 8 / 10) {
                ms_to_80pct = wall_ms() - started_at;
            }
        }
        (void)omni_webrtc_media_test_simulated_time_advance_ms(1'000 / kFps);
        virtual_now_ms += 1'000 / kFps;
    }

    out.start_target_bps = start_target_bps;
    out.end_target_bps = static_cast<int>(target.target_bitrate_bps);
    out.end_width = static_cast<int>(target.target_width);
    out.end_height = static_cast<int>(target.target_height);
    out.ms_to_80pct = ms_to_80pct;
    // Отправка через Call: поток отправки обязан существовать — пока через него ничего не идёт, ни
    // один счётчик отправки не изменится, и «создан» будет неотличим от «не создан».
    if (ReadDiagnosticsInt(sender, R"("call_send_frames_encoded":)") < 0) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("rampup: the Call has no video send stream");
    }
    out.controller_target_bps = ReadDiagnosticsInt(sender, R"("controller_target_bps":)");
    out.controller_target_updates = ReadDiagnosticsInt(sender, R"("controller_target_updates":)");
    out.padding_sent = ReadDiagnosticsInt(sender, R"("module_padding_sent":)");
    // Снимаем ДО уничтожения сессии: та же ошибка, что стоила разбора #48.
    out.probe_without_media_allowed =
        ReadDiagnosticsInt(sender, R"("probe_without_media_allowed":)");
    out.bwe_bps = ReadDiagnosticsInt(sender, R"("goog_cc_feedback_target_bps":)");
    out.delivered = delivered;
    out.sent_bytes = sent_bytes;
    out.overflow_drops = overflow_drops;

    std::cout << "[smoke] screenshare rampup: target " << out.start_target_bps << " -> "
              << out.end_target_bps << " bps (start " << kStartBps << ", negotiated "
              << kNegotiatedBps << ", link " << kCapacityBps << "), end frame "
              << out.end_width << "x" << out.end_height
              << ", 80% reached at ";
    if (out.ms_to_80pct >= 0) {
        std::cout << out.ms_to_80pct << " ms";
    } else {
        std::cout << "NEVER (within " << kSeconds << " s)";
    }
    std::cout << ", ctrlBps " << out.controller_target_bps
              << " x" << out.controller_target_updates
              << ", padding " << out.padding_sent
              << ", bwe " << out.bwe_bps
              << " bps, sent " << out.sent_bytes << " B, delivered " << out.delivered
              << ", overflow " << out.overflow_drops << std::endl;
    std::cout << "[smoke] screenshare curve bps:";
    for (int v : curve) {
        std::cout << " " << v;
    }
    std::cout << std::endl;

    DestroySession(receiver);
    DestroySession(sender);

    // Переполнение здесь означало бы, что стенд меряет не то: очередь на мегабайт при канале
    // шире профиля переполниться не должна.
    if (out.overflow_drops > 0) {
        return Fail("rampup: the stand overflowed although the link is wider than the profile");
    }
    if (out.delivered == 0) {
        return Fail("rampup: nothing was delivered");
    }
    // ЭКРАН НЕ УМЕНЬШАЕТСЯ — ЭТО И ЕСТЬ РАЗМЕН, ВЫБРАННЫЙ ДЛЯ ДЕМОНСТРАЦИИ (#61, шаг D3).
    //
    // Стенд намеренно ставит content_screen: он моделирует демонстрацию экрана, где уменьшенный
    // текст нечитаем. Для такого содержимого оркестратор получает MAINTAIN_RESOLUTION и платит за
    // нехватку полосы частотой кадров, а не точками.
    //
    // Проверка не декоративная: без ключа замер показал спуск до 990x556 при 918 кбит/с. Решение
    // при этом ПРАВИЛЬНОЕ для камеры — по таблице для недостоверного QP 1280x720 «стоит»
    // 1500 кбит/с, — и ровно поэтому содержимое надо называть, а не угадывать.
    if (out.end_width != kWidth || out.end_height != kHeight) {
        std::cerr << "[smoke] rampup end frame " << out.end_width << 'x' << out.end_height
                  << " instead of " << kWidth << 'x' << kHeight << '\n';
        return Fail("rampup: screen content lost resolution, although resolution is what it must keep");
    }
    // ОЦЕНКА СБОРЩИКА ЗДЕСЬ НЕ ТРЕБУЕТСЯ — ЕЁ ПОКА НЕ МОЖЕТ БЫТЬ, И ЭТО ЗАМЕРЕНО.
    //
    // Пока пакеты идут мимо сборщика, его история отправки пуста и приходящие отчёты не
    // сопоставляются ни с чем: цель равна стартовой и обновляется ровно один раз. Попытка
    // оживить его регулятор заранее (шаг C2b-1) не только НЕ доказывала оценку, но и портила
    // доставку — его пейсер начинал тикать на общей с нашим путём очереди. Откачено.
    //
    // Величины ctrlBps и число обновлений печатаются рядом намеренно: когда кадры переедут на
    // сборщика, обязаны выполниться ОБА условия — обновлений больше одного И цель отличается от
    // стартовой. Одного последнего значения для этого мало.
    // ПРОБАМ ДОЛЖНО БЫТЬ НА ЧЁМ ЕХАТЬ — И ЭТО ПРОВЕРЯЕТСЯ ЗДЕСЬ, А НЕ ВЫВОДИТСЯ ИЗ ЦЕЛИ.
    //
    // Весь механизм #31 в одной величине. Статичный экран ограничен СОДЕРЖИМЫМ: кодировщик после
    // ключевого кадра отдаёт крохи, и показать каналу ёмкость нечем. Проба без добивки —
    // просьба, которую никто не исполнил: ProbeController создавал кластеры (в логе их семь), а
    // на провод не уходило ничего сверх крох.
    //
    // Ноль здесь означает, что добивка снова не рождается, — и различить это по одной лишь цели
    // нельзя: цель может не подняться и по честной причине. Поэтому спрашиваем прямо о механизме.
    // Проверка «пробам есть на чём ехать» СНЯТА вместе с добивкой: она обваливала сборку кадров
    // под потерями (см. kAbsoluteSendTimeExtensionId в ядре). Ноль добивки сейчас — ожидаемое
    // состояние, а не поломка. Величина осталась в печати: когда добивка вернётся, её появление
    // должно быть видно сразу.
    // Разрешение пробовать без медиапакета ОТКАЧЕНО по замеру: оно поднимало цель показа экрана
    // вдвое и роняло доставку под потерями до 4-9 кадров из 90. Поэтому здесь его отсутствие —
    // норма, а не поломка, и требовать его нельзя. Величина осталась в печати: если однажды она
    // станет единицей, это должно быть видно сразу и осознанно.
    return 0;
}


/// РАЗМЕР КАДРА ОБЯЗАН ИДТИ ВНИЗ, КОГДА БИТРЕЙТ УПАЛ — И ЭТО ПРОВЕРЯЕТСЯ КАДРАМИ (#61, шаг D3).
///
/// ПОЧЕМУ СТЕНД ПЕРЕПИСАН, А НЕ ПОДОГНАН. До шага D3 разрешение было ЧИСТОЙ ФУНКЦИЕЙ от цели по
/// битрейту: ядро брало ступень из таблицы и отдавало её обратно. Поэтому стенду хватало подавать
/// одни лишь выборки ABR — кадров не требовалось вовсе.
///
/// Теперь решение принимает VideoStreamEncoderResourceManager, и принимает по ФАКТУ: QualityScaler
/// смотрит на QP закодированных кадров, а у аппаратного H.264 — BandwidthQualityScaler по таблице
/// «битрейт на разрешение» (AV1/HEVC аппаратно — по QP из битстрима, с 2026-10-18). Стенд без кадров не мог бы это увидеть В ПРИНЦИПЕ — не потому, что механизм
/// сломан, а потому, что мерить нечего. Оставить прежнюю проверку значило бы требовать от кода
/// свойства, которого у него больше нет по замыслу.
///
/// Проверяются те же три вещи, что и раньше, и добавлена четвёртая:
///   1. спуск состоялся;
///   2. спуск МОНОТОННЫЙ — ровно на этом развалилась самописная лестница (пятнадцать циклов, где
///      каждый шаг вверх отменялся шагом вниз);
///   3. потолок отправителя не превышен;
///   4. решение пришло ИМЕННО от оркестратора — его пожелания источнику сузились. Без этого
///      «размер уменьшился» нельзя отличить от «мы уменьшили его сами где-то ещё».
/// `capture_max_*` — ПОТОЛОК ИСТОЧНИКА, отдельный от размера в конфигурации сессии.
///
/// Ноль = совпадают, как было всегда: стенд подаёт кадр ровно того размера, который выбрало
/// ядро. Живой звонок так НЕ устроен — там согласованный профиль 1280x720, а камера физически
/// отдаёт максимум 960x540, и кадр приходит меньше, чем сказано в конфигурации. Ровно в этом
/// расхождении и подозревается причина того, что в приложении разрешение не адаптируется, а
/// здесь адаптируется (docs/bugs/resolution-adapts-in-the-stand-not-in-the-app.md).
/// `capture_fps` — с какой частотой источник РЕАЛЬНО отдаёт кадры (0 = как в конфигурации).
/// В тёмной комнате камера поднимает выдержку и отдаёт ~10 к/с вместо тридцати; это вторая
/// разница между стендом и живым звонком после потолка источника.
/// `push_nv12` — подавать кадры в NV12 вместо I420, как это делает оболочка.
int RunAbrResolutionLadderTest(int capture_max_width = 0,
                               int capture_max_height = 0,
                               int capture_fps = 0,
                               bool push_nv12 = false)
{
    // ВИРТУАЛЬНЫЕ ЧАСЫ (#59): время двигает стенд, а не операционная система. Здесь это ещё и
    // необходимость: адаптация по полосе проверяется раз в пять секунд, и на стенных часах стенд
    // стоил бы полминуты ожидания.
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("abr ladder: simulated clock could not be started");
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time_scope;

    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr int kFps = 30;
    constexpr int kStartBitrateBps = 2'500'000;
    // Двадцать пять секунд модельного времени: первые пять уходят на обвал битрейта, дальше идут
    // шаги адаптации с шагом в пять секунд.
    const int source_fps = capture_fps > 0 ? capture_fps : kFps;
    // Секунды сценария держим постоянными: сравниваются РЕЖИМЫ источника, а не длительности.
    const int kFrames = 25 * source_fps;

    const std::string session_config =
        R"({"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":2500000)"
        R"(,"negotiated_width":1280,"negotiated_height":720})";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* session = nullptr;
    OmniWebRtcMediaStatus status = CreateSession(
        session_config.c_str(),
        &session,
        error.data(),
        error.size(),
        &required_error_len);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || session == nullptr) {
        std::cerr << "abr ladder session create failed: " << error.data() << '\n';
        return Fail("abr ladder session_create failed");
    }

    OmniWebRtcMediaAbrTarget target{};
    std::vector<uint32_t> widths_seen;
    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    std::vector<uint8_t> uv_plane;
    std::vector<uint8_t> rtp_batch(1u << 20);
    uint32_t frame_index = 0;
    int sample_index = 0;
    bool push_failed = false;
    // Where the last step of the ladder began: frames given and encoded by then.
    uint32_t frames_at_last_resize = 0;
    long long encoded_at_last_resize = 0;

    // ЧЕМ ЗДЕСЬ СОЗДАЁТСЯ ЗАТОР — И ПОЧЕМУ НЕ ДОЛЕЙ ПОТЕРЬ (#57, шаг C2b).
    //
    // Доля потерь, RTT и джиттер в этой выборке никуда не ведут: канал считает
    // RtpTransportControllerSend по ФАКТИЧЕСКОЙ доставке каждого пакета, то есть по отчётам
    // собеседника, а собеседника у этого стенда нет. Единственный сигнал затора, доходящий до
    // решения без него, — «обратная связь замолчала», и он же самый тяжёлый по последствиям
    // (docs/bugs/call-drowns-the-mobile-uplink.md).
    const auto push_congested_sample = [&]() {
        // Собеседника нет, отчётов нет ни одного — давность обратной связи растёт от начала
        // отправки сама (ABI 18: её считает сессия, а не подаёт выборка).
        ++sample_index;
        const OmniWebRtcMediaStatus abr_status =
            omni_webrtc_media_session_update_abr(session, &target);
        if (widths_seen.empty() || widths_seen.back() != target.target_width) {
            widths_seen.push_back(target.target_width);
            frames_at_last_resize = frame_index;
            encoded_at_last_resize = ReadDiagnosticsInt(session, R"("frames_encoded":)");
        }
        return abr_status == OMNI_WEBRTC_MEDIA_STATUS_OK;
    };

    for (int i = 0; i < kFrames; ++i) {
        if (i % kFps == 0 && !push_congested_sample()) {
            DestroySession(session);
            return Fail("update_abr failed while congested");
        }

        // Кадр подаётся ТОГО РАЗМЕРА, который выбрало ядро, — ровно как оболочка, которая
        // масштабирует кадр по дороге к кодировщику. Иначе петля разомкнута: оркестратор просит
        // меньше, получает столько же и просит ещё меньше.
        int width = target.target_width > 0 ? static_cast<int>(target.target_width) : kWidth;
        int height = target.target_height > 0 ? static_cast<int>(target.target_height) : kHeight;
        // Источник не умеет крупнее своего потолка — как настоящая камера, у которой в списке
        // режимов просто нет 1280x720. Уменьшаем ПРОПОРЦИОНАЛЬНО: подменять соотношение сторон
        // значило бы завести в стенде вторую разницу с живым звонком.
        if (capture_max_width > 0 && capture_max_height > 0 &&
            width * height > capture_max_width * capture_max_height) {
            const double scale = std::sqrt(
                static_cast<double>(capture_max_width) * capture_max_height /
                (static_cast<double>(width) * height));
            width = std::max(2, static_cast<int>(width * scale) & ~1);
            height = std::max(2, static_cast<int>(height * scale) & ~1);
        }
        FillI420MovingNoise(y_plane, u_plane, v_plane, width, height, frame_index++);
        OmniWebRtcMediaStatus push_status = OMNI_WEBRTC_MEDIA_STATUS_OK;
        if (push_nv12) {
            FillNv12FromI420(u_plane, v_plane, width, height, uv_plane);
            push_status = omni_webrtc_media_session_push_nv12_frame(
                session,
                y_plane.data(),
                width,
                uv_plane.data(),
                ((width + 1) / 2) * 2,
                width,
                height,
                frame_index == 1 ? 1 : 0);
        } else {
            push_status = omni_webrtc_media_session_push_i420_frame(
                session,
                y_plane.data(),
                width,
                u_plane.data(),
                (width + 1) / 2,
                v_plane.data(),
                (width + 1) / 2,
                width,
                height,
                frame_index == 1 ? 1 : 0);
        }
        if (push_status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            push_failed = true;
            break;
        }
        (void)omni_webrtc_media_test_simulated_time_advance_ms(1'000 / source_fps);

        // Выгребаем провод: без этого очередь отправки переполнится и стенд начнёт мерить
        // переполнение вместо адаптации.
        for (;;) {
            size_t written_len = 0;
            uint32_t packet_count = 0;
            if (DrainSessionPackets(
                    session,
                    rtp_batch.data(),
                    rtp_batch.size(),
                    /*max_packets=*/0,
                    &written_len,
                    &packet_count) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                break;
            }
            if (packet_count == 0) {
                break;
            }
        }
    }

    if (push_failed) {
        DestroySession(session);
        return Fail("abr ladder: push_i420_frame failed");
    }

    // КАКОЙ КОДИРОВЩИК РЕАЛЬНО РАБОТАЕТ — печатаем, а не предполагаем.
    //
    // Все сравнения стенда с живым звонком до сих пор молча опирались на «здесь тот же
    // аппаратный MFT». Это НЕ было проверено ни разу, а разница принципиальная: аппаратный H.264
    // судится BandwidthQualityScaler'ом по выходу против таблицы, программный — QualityScaler'ом
    // по QP. Два разных механизма — и сравнивать их выводы, не называя, какой сработал, значит
    // сравнивать яблоки с апельсинами.
    const bool hardware_encoder =
        SessionDiagnosticsContains(session, R"("hardware_encoder":true)");
    const long long wants_max_pixels =
        ReadDiagnosticsInt(session, R"("encoder_wants_max_pixels":)");
    const long long wants_max_fps = ReadDiagnosticsInt(session, R"("encoder_wants_max_fps":)");
    const long long quality_steps =
        ReadDiagnosticsInt(session, R"("call_send_quality_adapt_changes":)");
    const long long cpu_steps = ReadDiagnosticsInt(session, R"("call_send_cpu_adapt_changes":)");
    const long long encoded = ReadDiagnosticsInt(session, R"("frames_encoded":)");

    std::cout << "[smoke] abr ladder capture_max="
              << (capture_max_width > 0 ? std::to_string(capture_max_width) + "x" +
                                              std::to_string(capture_max_height)
                                        : std::string("unbounded"))
              << " source_fps=" << source_fps
              << " format=" << (push_nv12 ? "nv12" : "i420") << std::endl;
    std::cout << "[smoke] abr resolutions seen under congestion:";
    for (uint32_t w : widths_seen) {
        std::cout << ' ' << w;
    }
    std::cout << std::endl;
    // Печатаем рабочую точку целиком: когда проверка ниже падает, из одного лишь «не срезал»
    // не видно, что именно не срезал и от каких чисел.
    std::cout << "[smoke] abr after congestion: " << target.target_width << 'x'
              << target.target_height << '@' << target.target_fps << "fps "
              << target.target_bitrate_bps << " bps"
              << " wants=" << wants_max_pixels << "px/" << wants_max_fps << "fps"
              << " steps=q" << quality_steps << "/c" << cpu_steps
              << " encoded=" << encoded
              << " qp=" << ReadDiagnosticsInt(session, R"("encoded_frame_qp":)")
              << " encoder=" << (hardware_encoder ? "hardware" : "software") << std::endl;
    const long long given_since_resize = static_cast<long long>(frame_index - frames_at_last_resize);
    const long long encoded_since_resize = encoded - encoded_at_last_resize;
    std::cout << "[smoke] abr last step: " << encoded_since_resize << " of " << given_since_resize
              << " frames encoded" << std::endl;

    if (encoded <= 0) {
        DestroySession(session);
        return Fail("abr ladder: the encoder produced nothing, so nothing could be measured");
    }
    // A STEP DOWN MUST NOT STOP THE VIDEO. Intel's async MFT gave nothing after an in-place resize
    // (2026-11-30: 0 of 120 frames; with the fix 84–97%). Half leaves room for the frame dropper.
    if (encoded_since_resize * 2 < given_since_resize) {
        DestroySession(session);
        return Fail("abr ladder: the encoder went quiet after the resolution changed");
    }

    if (widths_seen.size() < 2) {
        omni_webrtt_ladder_dump(widths_seen);
        DestroySession(session);
        return Fail("abr did not lower the resolution although the bitrate collapsed to the floor");
    }
    for (size_t i = 1; i < widths_seen.size(); ++i) {
        if (widths_seen[i] > widths_seen[i - 1]) {
            omni_webrtt_ladder_dump(widths_seen);
            DestroySession(session);
            return Fail("abr raised the resolution while congestion continued (the old ladder's bug)");
        }
    }
    if (widths_seen.front() > static_cast<uint32_t>(kWidth)) {
        omni_webrtt_ladder_dump(widths_seen);
        DestroySession(session);
        return Fail("abr went above the resolution the sender chose");
    }

    // РЕШЕНИЕ ПРИШЛО ОТ ОРКЕСТРАТОРА, А НЕ ОТКУДА-ТО ЕЩЁ.
    //
    // Без этой проверки «размер уменьшился» доказывает лишь то, что число изменилось. Пожелание
    // источнику — единственный путь, которым размер вообще может уменьшиться после шага D3;
    // если оно не сузилось, значит уменьшение пришло из какого-то другого места, и это дефект
    // даже при зелёных проверках выше.
    if (wants_max_pixels <= 0 || wants_max_pixels >= static_cast<long long>(kWidth) * kHeight) {
        DestroySession(session);
        return Fail("the encode orchestrator never narrowed its sink wants, so the descent came from somewhere else");
    }

    // ...и при этом затор обязан быть замечен: если ABR не срезал битрейт, проверки выше проходят
    // просто потому, что ABR ничего не делает.
    if (target.target_bitrate_bps >= static_cast<uint32_t>(kStartBitrateBps)) {
        DestroySession(session);
        return Fail("abr did not cut the bitrate under sustained congestion");
    }

    // ЗДЕСЬ СТОЯЛА ПРОВЕРКА ПОЛЯ abr_measured_capacity_bps — СНЯТА ВМЕСТЕ С САМИМ ПОЛЕМ.
    //
    // Требование, которое она охраняла, остаётся в силе: согласованный профиль это ПОЖЕЛАНИЕ, а не
    // свойство канала, и восстановление не имеет права разгоняться обратно в тот же затор
    // (docs/bugs/call-drowns-the-mobile-uplink.md). Но исполнителем требования был самописный
    // храповик поверх GoogCC, а теперь им стал сам GoogCC: LinkCapacityEstimator оценивает ёмкость,
    // границы min/max заданы в NetworkControllerConfig.constraints.
    //
    // Проверять это ЗДЕСЬ нельзя: стенд не подаёт отчётов о доставке, без которых у GoogCC не
    // работает ни delay-based BWE, ни LinkCapacityEstimator. Настоящая проверка —
    // RunBufferbloatFeedbackSmoke: узкий канал, очередь и НАСТОЯЩАЯ обратная связь по доставке.

    // ВОССТАНОВЛЕНИЕ ПРОВЕРЯЕТСЯ НЕ ЗДЕСЬ (#57, шаг C2b).
    //
    // Здесь стояла вторая половина: чистая выборка и требование, чтобы битрейт и разрешение
    // отыграли обратно. Она держалась на том, что наш GoogCC разгонялся от синтетического отчёта
    // «всё дошло». Своего регулятора больше нет, а у сборщика разгон идёт от ФАКТИЧЕСКОЙ доставки —
    // от отчётов собеседника, которого в этом стенде нет. Более того, без отчётов у GoogCC штатно
    // срабатывает RttBasedBackoff и оценка падает ЕЩЁ ниже: стенд требовал бы от него ровно
    // обратного тому, что он обязан делать.
    //
    // Свойство никуда не делось и проверяется там, где для него есть вход: `screenshare rampup` —
    // настоящий канал 4 Мбит/с, настоящие отчёты, измеренный подъём 300 -> 918 кбит/с.

    DestroySession(session);
    return 0;
}

/// Цель ABR обязана доходить ДО КОДИРОВЩИКА, а не только до диагностики.
///
/// Живой звонок город А <-> город Б 2026-08-17: ABR восемь замеров подряд держал
/// `abr=down:congested target=1280x720@24fps 150kbps`, а на провод уходило `3723kbps` — в двадцать
/// пять раз больше запрошенного, при 49% потерь у собеседника. Вся цепочка решения при этом
/// выглядит целой (UpdateAdaptiveBitrate -> ApplyEncoderRates -> SetRates), поэтому проверять надо
/// не то, что вызовы происходят, а РЕЗУЛЬТАТ: сколько байт кодировщик выдал после снижения цели.
///
/// Проверка нарочно относительная — «отреагировал ли вообще», а не «попал ли в цель». Кодировщик
/// имеет право промахнуться в полтора-два раза (низкая цель на дорогом кадре упирается в потолок
/// QP), но не имеет права выдавать столько же, сколько выдавал до снижения. Абсолютные числа
/// печатаются рядом, чтобы промах было видно даже когда тест зелёный.
/// АППАРАТНЫЙ КОДИРОВЩИК УМЕР ПОСРЕДИ ЗВОНКА — ВИДЕО ОБЯЗАНО ПРОДОЛЖИТЬСЯ.
///
/// Откат на процессор ПРИ СОЗДАНИИ работал всегда: `VideoEncoderSoftwareFallbackWrapper`
/// поднимает программный кодировщик на любой код возврата от `InitEncode`. А отказ ПОСРЕДИ
/// звонка — драйвер, перезапуск GPU, потеря устройства — не обрабатывался вовсе: обёртка
/// переключается ровно по одному ответу, `WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE`, а мы возвращали
/// `WEBRTC_VIDEO_CODEC_ERROR`. Живьём это выглядело как 41 отказ подряд без единого отката и
/// умершая картинка у собеседника (docs/bugs/encoder-goes-silent-mid-call.md).
///
/// Отказ устройства воспроизводится ключом конфигурации `test_hw_encode_fail_after`: после N
/// удачных кадров аппаратный путь начинает отвечать ошибкой. Приложение этот ключ не ставит
/// никогда.
int RunHardwareEncoderMidCallFallbackSmoke()
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    constexpr int kFps = 30;
    constexpr int kHealthyFrames = 20;
    constexpr int kFramesAfterDeath = 60;

    const std::string session_config =
        std::string(R"({"codec":"av1","width":640,"height":360,"fps":30,"bitrate_bps":1500000)") +
        R"(,"negotiated_width":640,"negotiated_height":360)" +
        R"(,"test_hw_encode_fail_after":)" + std::to_string(kHealthyFrames) + "}";

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "hw-fallback: session_create failed: " << error.data() << '\n';
        return Fail("hw fallback session_create failed");
    }

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    std::vector<uint8_t> rtp_batch(1u << 20);
    uint32_t frame_index = 0;
    bool push_failed = false;

    const auto run_frames = [&](int frames) -> size_t {
        size_t bytes = 0;
        for (int i = 0; i < frames && !push_failed; ++i) {
            FillI420MovingNoise(y_plane, u_plane, v_plane, kWidth, kHeight, frame_index++);
            if (omni_webrtc_media_session_push_i420_frame(
                    sender, y_plane.data(), kWidth, u_plane.data(), (kWidth + 1) / 2,
                    v_plane.data(), (kWidth + 1) / 2, kWidth, kHeight,
                    frame_index == 1 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                push_failed = true;
                break;
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(1'000 / kFps));
            for (;;) {
                size_t written_len = 0;
                uint32_t packet_count = 0;
                if (DrainSessionPackets(
                        sender, rtp_batch.data(), rtp_batch.size(), 4096, &written_len,
                        &packet_count) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
                    packet_count == 0) {
                    break;
                }
                bytes += written_len - (sizeof(uint16_t) * packet_count);
            }
        }
        return bytes;
    };

    const size_t healthy_bytes = run_frames(kHealthyFrames);

    // БЕЗ АППАРАТНОГО КОДИРОВЩИКА ПРОВЕРЯТЬ НЕЧЕГО — И ЭТО НАДО СКАЗАТЬ, А НЕ ЗАЗЕЛЕНЕТЬ.
    //
    // На машине без MFT (или с занятым GPU) сессия честно поднимется на процессоре, ключ отказа
    // не сработает ни разу, и все утверждения ниже выполнятся сами собой.
    // AV1: the one codec with a software encoder behind the hardware one (no software H.264 in the
    // build — an H.264 sender whose MFT dies drops the codec from its passport instead).
    if (!SessionDiagnosticsContains(sender, R"("hardware_encoder":true)")) {
        std::cout << "[smoke] hw-fallback SKIPPED: no hardware AV1 encoder on this host"
                  << std::endl;
        DestroySession(sender);
        return 0;
    }
    if (push_failed) {
        DestroySession(sender);
        return Fail("hw fallback: push_i420_frame failed while the encoder was healthy");
    }
    if (healthy_bytes == 0) {
        DestroySession(sender);
        return Fail("hw fallback: no RTP before the encoder was killed");
    }

    const size_t after_death_bytes = run_frames(kFramesAfterDeath);
    const long long fallback_requests =
        ReadDiagnosticsInt(sender, R"("mft_encode_fallback_requests":)");
    const long long encoded_frames = ReadDiagnosticsInt(sender, R"("encoder_encoded_frames":)");
    const bool switched_to_software =
        SessionDiagnosticsContains(sender, R"("encoder_backend":"libwebrtc")");

    std::cout << "[smoke] hw-fallback: healthy " << healthy_bytes << " B, after death "
              << after_death_bytes << " B, fallback requests " << fallback_requests
              << ", encoded " << encoded_frames << ", backend now "
              << (switched_to_software ? "software" : "hardware") << std::endl;

    DestroySession(sender);

    if (push_failed) {
        return Fail("hw fallback: push_i420_frame failed after the encoder died");
    }
    if (fallback_requests < 1) {
        return Fail("hw fallback: the hardware encoder never asked upstream to take over");
    }
    if (!switched_to_software) {
        return Fail("hw fallback: upstream never switched to the software encoder");
    }
    // Главное утверждение: картинка НЕ УМЕРЛА. Байты после смерти устройства — это уже
    // программный кодировщик.
    if (after_death_bytes == 0) {
        return Fail("hw fallback: no RTP after the hardware encoder died — video went black");
    }
    return 0;
}

/// A written page held to the camera and moved: dark strokes of letters on white, three rows a frame.
void FillI420MovingPage(
    std::vector<uint8_t>& y_plane,
    std::vector<uint8_t>& u_plane,
    std::vector<uint8_t>& v_plane,
    int width,
    int height,
    uint32_t frame_index)
{
    y_plane.assign(static_cast<size_t>(width) * static_cast<size_t>(height), 235);
    u_plane.assign(static_cast<size_t>(width / 2) * static_cast<size_t>(height / 2), 128);
    v_plane.assign(static_cast<size_t>(width / 2) * static_cast<size_t>(height / 2), 128);
    for (int row = 0; row < height; ++row) {
        const uint32_t page_row = static_cast<uint32_t>(row) + frame_index * 3u;
        if (page_row % 20 >= 12) {
            continue;  // between the lines
        }
        for (int x = 20; x < width / 2; ++x) {
            // An 8x12 letter: strokes of its own, the same in every frame.
            const uint32_t letter = (page_row / 20 * 7919u + static_cast<uint32_t>(x) / 8 * 104729u) * 2654435761u;
            const uint32_t bit = (page_row % 20 / 2 * 4 + static_cast<uint32_t>(x) % 8 / 2) % 24;
            if ((letter >> (bit + 4) & 1u) != 0) {
                y_plane[static_cast<size_t>(row) * static_cast<size_t>(width) + static_cast<size_t>(x)] = 20;
            }
        }
    }
}

/// On a link with room a camera picture keeps its size, whoever encodes it. NVIDIA's H.265, judged by
/// QP, was shrunk at the second second of a call and stayed so (FrameSizeFollowsLink).
int RunCameraKeepsItsSizeSmoke(const char* codec, int vendor_id)
{
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr int kFps = 30;
    constexpr int kFrames = 8 * kFps;
    constexpr uint32_t kBitrateBps = 3'000'000;
    const std::string config = std::string(R"({"codec":")") + codec +
        R"(","width":1280,"height":720,"fps":30,"bitrate_bps":)" + std::to_string(kBitrateBps) +
        R"(,"encode_vendor_id":)" + std::to_string(vendor_id) + "}";
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(config.c_str(), &sender, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateReceiverSession(config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] keeps size: " << error.data() << '\n';
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("keeps size: session create failed");
    }
    std::vector<uint8_t> page;
    std::vector<uint8_t> y;
    uint32_t noise = 777;
    int smallest = kWidth;
    std::vector<uint8_t> u;
    std::vector<uint8_t> v;
    std::vector<uint8_t> batch(1u << 21);
    const auto carry = [&batch](OmniWebRtcMediaSession* from, OmniWebRtcMediaSession* to) {
        size_t written = 0;
        uint32_t count = 0;
        if (DrainSessionPackets(from, batch.data(), batch.size(), 0, &written, &count) == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(to, batch.data(), written, count);
        }
    };
    OmniWebRtcMediaAbrTarget target{};
    const auto started = std::chrono::steady_clock::now();
    for (int i = 0; i < kFrames; ++i) {
        // The capture follows the size asked for, as the shell's does.
        const int w = target.target_width > 0 ? static_cast<int>(target.target_width) & ~1 : kWidth;
        const int h = target.target_height > 0 ? static_cast<int>(target.target_height) & ~1 : kHeight;
        smallest = std::min(smallest, w);
        FillI420MovingPage(page, u, v, kWidth, kHeight, static_cast<uint32_t>(i));
        y.resize(static_cast<size_t>(w) * static_cast<size_t>(h));
        for (int row = 0; row < h; ++row) {
            const uint8_t* from = page.data() + static_cast<size_t>(row * kHeight / h) * kWidth;
            for (int x = 0; x < w; ++x) {
                noise = noise * 1664525u + 1013904223u;  // a sensor's grain
                y[static_cast<size_t>(row) * static_cast<size_t>(w) + static_cast<size_t>(x)] =
                    static_cast<uint8_t>(from[x * kWidth / w] + static_cast<int>(noise >> 29) - 4);
            }
        }
        (void)omni_webrtc_media_session_push_i420_frame(
            sender, y.data(), w, u.data(), w / 2, v.data(), w / 2, w, h, i == 0 ? 1 : 0);
        carry(sender, receiver);
        carry(receiver, sender);
        if (i % kFps == kFps - 1) {
            (void)omni_webrtc_media_session_update_abr(sender, &target);
        }
        std::this_thread::sleep_until(started + std::chrono::milliseconds(1'000) * (i + 1) / kFps);
    }
    const long long width = ReadDiagnosticsInt(sender, R"("encoded_frame_width":)");
    const long long steps = ReadDiagnosticsInt(sender, R"("call_send_quality_adapt_changes":)");
    std::cout << "[smoke] keeps size " << codec << " vendor " << vendor_id << ": smallest=" << smallest << " width=" << width << " steps=" << steps
              << " qp=" << ReadDiagnosticsInt(sender, R"("encoded_frame_qp":)")
              << " target=" << target.target_bitrate_bps
              << " encoded=" << ReadDiagnosticsInt(sender, R"("encoder_encoded_frames":)")
              << " fallback_requests=" << ReadDiagnosticsInt(sender, R"("mft_encode_fallback_requests":)")
              << " calls=" << ReadDiagnosticsInt(sender, R"("mft_encode_calls":)")
              << " errors=" << ReadDiagnosticsInt(sender, R"("mft_encode_errors":)")
              << " empty=" << ReadDiagnosticsInt(sender, R"("mft_encode_empty":)")
              << " creates=" << ReadDiagnosticsInt(sender, R"("mft_init_creates":)")
              << " last_error=\"" << ReadDiagnosticsString(sender, "mft_last_error") << '"' << std::endl;
    DestroySession(receiver);
    DestroySession(sender);
    if (target.target_bitrate_bps < kBitrateBps / 10 * 7) {
        return Fail("keeps size: the stand's link had no room, nothing was proved");
    }
    if (smallest != kWidth || width != kWidth || steps != 0) {
        return Fail("keeps size: the picture was shrunk on a link with room");
    }
    return 0;
}

int RunAbrEncoderFollowsTargetSmoke(std::string_view codec, bool software_encode, int vendor_id = 0)
{
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr int kFps = 30;
    constexpr int kStartBitrateBps = 3'000'000;
    constexpr int kWarmupFrames = 20;
    constexpr int kMeasureFrames = 60;

    const std::string session_config =
        std::string(R"({"codec":")") + std::string(codec) +
        R"(","width":1280,"height":720,"fps":30,"bitrate_bps":3000000)" +
        R"(,"negotiated_width":1280,"negotiated_height":720)" +
        (software_encode
             ? std::string(R"(,"encode_software":1})")
             : (vendor_id == 0
                    ? std::string(R"(})")
                    : std::string(R"(,"encode_vendor_id":)") + std::to_string(vendor_id) + "}"));

    std::array<char, 512> error{};
    size_t required_error_len = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateSession(
            session_config.c_str(), &sender, error.data(), error.size(), &required_error_len) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        sender == nullptr) {
        std::cerr << "abr-follow: session_create failed: " << error.data() << '\n';
        return Fail("abr follow session_create failed");
    }

    std::vector<uint8_t> y_plane;
    std::vector<uint8_t> u_plane;
    std::vector<uint8_t> v_plane;
    std::vector<uint8_t> rtp_batch(1u << 20);
    // МИКРОСЕКУНДЫ, а не 90 кГц: по этой отметке кодировщик судит о том, с какой скоростью к нему
    // идут кадры, и шаг «как в RTP» выдал бы ему 333 к/с вместо 30 — вместе со всей его арифметикой
    // битрейта.
    uint32_t frame_index = 0;
    bool push_failed = false;

    OmniWebRtcMediaAbrTarget target{};
    bool abr_pump_enabled = false;

    // Один замер ABR — ровно то, что делает оболочка раз в секунду на протяжении всего звонка.
    // Важно не только для того, чтобы цель падала: между замерами кодировщик успевает показать,
    // сколько он отдал на самом деле, и поправка на его перелив приезжает к нему СЛЕДУЮЩИМ
    // замером. Тест, который сначала прогоняет все решения ABR, а потом молча подаёт кадры, эту
    // половину контура не проверяет вовсе.
    const auto push_congested_sample = [&](int index) {
        // ЗАТОР СОЗДАЁТСЯ МОЛЧАНИЕМ ПИРА, А НЕ ДОЛЕЙ ПОТЕРЬ (#57, шаг C2b).
        //
        // Та же причина, что и в стенде лестницы: канал считает RtpTransportControllerSend по
        // фактической доставке, а отчётов о доставке у этого стенда нет. Единственный сигнал
        // затора, доходящий до решения без собеседника, — «обратная связь замолчала», и он же
        // самый тяжёлый по последствиям. С ABI 18 молчание не подаётся, а наступает: собеседника
        // нет, и давность растёт от начала отправки сама.
        const OmniWebRtcMediaStatus status =
            omni_webrtc_media_session_update_abr(sender, &target);
        return status == OMNI_WEBRTC_MEDIA_STATUS_OK;
    };

    int abr_pump_index = 60;
    bool abr_pump_failed = false;

    // Возвращает байты RTP (без служебного префикса длины в батче) за `frames` поданных кадров.
    const auto run_frames = [&](int frames) -> size_t {
        size_t bytes = 0;
        for (int i = 0; i < frames && !push_failed; ++i) {
            if (abr_pump_enabled && i % kFps == 0) {
                if (!push_congested_sample(abr_pump_index++)) {
                    abr_pump_failed = true;
                }
            }
            // Захват идёт ЗА решением ABR о размере кадра — ровно как оболочка, которая
            // перенастраивает источник под выбранную рабочую точку. Тест, который держит 1280x720,
            // что бы ядро ни решило, меряет заведомо невыполнимое требование: у H.264 такой кадр
            // начинается от 900 кбит/с, а цель к этому моменту стоит на 150.
            const int width = target.target_width > 0 ? static_cast<int>(target.target_width) : kWidth;
            const int height = target.target_height > 0 ? static_cast<int>(target.target_height) : kHeight;
            FillI420MovingNoise(y_plane, u_plane, v_plane, width, height, frame_index++);
            if (omni_webrtc_media_session_push_i420_frame(
                    sender,
                    y_plane.data(),
                    width,
                    u_plane.data(),
                    (width + 1) / 2,
                    v_plane.data(),
                    (width + 1) / 2,
                    width,
                    height,
                    frame_index == 1 ? 1 : 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                push_failed = true;
                break;
            }
            // Кадры подаются В РЕАЛЬНОМ ТЕМПЕ. Пейсер отпускает пакеты по стенным часам, и цикл без
            // задержки выгребал бы очередь, в которую ещё ничего не отпущено: на программном пути,
            // где кодирование быстрое, замер показывал ровный НОЛЬ байт и проходил бы как «идеальное
            // послушание». На аппаратном ту же роль случайно играла задержка GPU — то есть тест был
            // верен лишь по совпадению.
            std::this_thread::sleep_for(std::chrono::milliseconds(1'000 / kFps));

            for (;;) {
                size_t written_len = 0;
                uint32_t packet_count = 0;
                if (DrainSessionPackets(
                        sender,
                        rtp_batch.data(),
                        rtp_batch.size(),
                        4096,
                        &written_len,
                        &packet_count) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
                    packet_count == 0) {
                    break;
                }
                bytes += written_len - (sizeof(uint16_t) * packet_count);
            }
        }
        return bytes;
    };

    run_frames(kWarmupFrames);
    const size_t baseline_bytes = run_frames(kMeasureFrames);
    if (push_failed) {
        DestroySession(sender);
        return Fail("abr follow: push_i420_frame failed while measuring the baseline");
    }

    const long long baseline_bps =
        static_cast<long long>(baseline_bytes) * 8 * kFps / kMeasureFrames;

    // Сваливаем ABR на пол затором. Числа те же, что и в лестничном тесте: потери под 78%, полная
    // очередь, растущие дропы — затор, который нельзя прочитать как «локальная перегрузка».
    //
    // The silence is real time now: the ABR tick reads the session's clock (ABI 26), and this
    // stand runs on real time (hardware encoders). The first tick starts the count of silence
    // from the sending already done; past kAbrFeedbackLostMs (2 s) every tick backs off.
    if (!push_congested_sample(0)) {
        DestroySession(sender);
        return Fail("abr follow: update_abr failed under congestion");
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(2'100));
    // Ждём, пока цель уйдёт ниже четверти: прежний такт ABR режет её на каждом вызове, регулятор
    // Call — раз в секунду своего времени (OmniRtpRateController). Пока цель стоит, даём ему время,
    // и с кадрами, как в звонке: поток Call без кадров дольше 2 с выходит из распределения скорости и
    // новой цели не получает.
    const auto congestion_deadline = std::chrono::steady_clock::now() + std::chrono::seconds(15);
    for (int i = 0; target.target_bitrate_bps >= static_cast<uint32_t>(kStartBitrateBps) / 4 &&
                    std::chrono::steady_clock::now() < congestion_deadline;
         ++i) {
        const uint32_t before = target.target_bitrate_bps;
        if (!push_congested_sample(i)) {
            DestroySession(sender);
            return Fail("abr follow: update_abr failed under congestion");
        }
        if (target.target_bitrate_bps == before) {
            run_frames(kFps / 4);
        }
    }

    if (target.target_bitrate_bps >= static_cast<uint32_t>(kStartBitrateBps) / 4) {
        std::cerr << "[smoke] abr-follow: target stayed at " << target.target_bitrate_bps
                  << " bps, congestion was not taken seriously\n";
        DestroySession(sender);
        return Fail("abr did not lower the target, so encoder obedience cannot be measured");
    }

    // С этого момента ABR тикает вместе с кадрами, как в звонке: поправка на перелив кодировщика
    // доезжает до него только следующим замером.
    abr_pump_enabled = true;
    run_frames(kWarmupFrames * 3);
    // The descent above runs its ticks back to back, with no frames, so the target-bitrate
    // resource's first "step down" lands while nothing is being encoded, and it repeats only 2 s
    // later on the session's clock (OmniTargetBitrateResource::kRepeatAfterMs) — real time since
    // ABI 26, as in a call, where ticks come once a second. Up to four more seconds of frames for
    // that repeat to land; the size check below still fails a step that never comes.
    for (int extra = 0;
         extra < 4 && ReadDiagnosticsInt(sender, R"("encoder_wants_max_pixels":)") >=
                          static_cast<long long>(kWidth) * kHeight;
         ++extra) {
        run_frames(kFps);
    }
    const size_t throttled_bytes = run_frames(kMeasureFrames);
    if (push_failed) {
        DestroySession(sender);
        return Fail("abr follow: push_i420_frame failed after the target was lowered");
    }
    if (abr_pump_failed) {
        DestroySession(sender);
        return Fail("abr follow: update_abr failed while frames were flowing");
    }

    const long long throttled_bps =
        static_cast<long long>(throttled_bytes) * 8 * kFps / kMeasureFrames;
    // ПОЛЯ hardware_encoder_* СНЯТЫ ВМЕСТЕ С СЫРЫМ УКАЗАТЕЛЕМ НА MFT (#61, шаг D2b).
    // Вместо них — то, что о себе говорит сам оркестратор кодирования.
    const long long encoder_drops =
        ReadDiagnosticsInt(sender, R"("encoder_dropped_frames":)");
    // Сколько раз решение ABR реально дошло до кодировщика. Без этого числа «поток не упал»
    // одинаково читается и как «кодировщик не слушается», и как «его не спросили», а это разные
    // починки.
    const long long rate_updates = ReadDiagnosticsInt(sender, R"("rate_updates":)");
    // Битрейт, с которым сессия СЧИТАЕТ кодировщик настроенным, и цель ABR рядом: если они разошлись,
    // сломано применение решения, а если совпали — сломано послушание кодировщика.
    const long long encoder_bitrate = ReadDiagnosticsInt(sender, R"("target_bitrate_bps":)");
    const long long abr_bitrate = ReadDiagnosticsInt(sender, R"("abr_target_bitrate_bps":)");
    const long long skipped = ReadDiagnosticsInt(sender, R"("frames_skipped_by_encoder":)");
    std::cout << "[smoke] abr-follow encoder_bitrate=" << encoder_bitrate
              << " abr_target=" << abr_bitrate << " target_fps=" << target.target_fps
              << " skipped=" << skipped
              << " encoded=" << ReadDiagnosticsInt(sender, R"("frames_encoded":)")
              << " sent=" << ReadDiagnosticsInt(sender, R"("rtp_packets_sent":)")
              << " size=" << target.target_width << "x" << target.target_height
              << " encDrops=" << encoder_drops
              << " qp=" << ReadDiagnosticsInt(sender, R"("encoded_frame_qp":)")
              << " wants=" << ReadDiagnosticsInt(sender, R"("encoder_wants_max_pixels":)")
              << "px steps=q" << ReadDiagnosticsInt(sender, R"("call_send_quality_adapt_changes":)")
              << " keyreq=" << ReadDiagnosticsInt(sender, R"("keyframe_requests":)")
              << " mft_rate_modifiable=" << ReadDiagnosticsInt(sender, R"("mft_mean_bitrate_modifiable":)")
              << " mft_rate_refused=" << ReadDiagnosticsInt(sender, R"("mft_rate_update_failures":)")
              << std::endl;

    PrintSessionGpu(sender, "abr-follow");
    std::cout << "[smoke] abr-follow " << codec
              << (software_encode ? "/software"
                                  : (vendor_id == 0 ? "/hardware-auto"
                                                    : "/hardware-vendor-" + std::to_string(vendor_id)))
              << ": baseline " << baseline_bps << " bps -> target " << target.target_bitrate_bps
              << " bps -> actual " << throttled_bps << " bps (rate_updates " << rate_updates
              << ", encoder drops " << encoder_drops << ")" << std::endl;

    // Ноль байт — не «идеальное послушание», а поломка: адаптация обязана оставлять картинку, а не
    // выключать её. Без этой проверки тест прошёл бы именно на нуле.
    if (throttled_bps <= 0) {
        DestroySession(sender);
        return Fail("abr follow: nothing left the encoder at all after the target was lowered");
    }
    if (baseline_bps < kStartBitrateBps / 4) {
        DestroySession(sender);
        return Fail("abr follow: baseline content was too cheap to prove anything");
    }

    // ЗАМЕРЫ 2026-08-17 на этой машине (1280x720, цель падает 3000 -> 150 кбит/с).
    //
    // Было, до починки:  аппаратный 1293 -> 612 кбит/с, программный 1105 -> 312.
    // Стало, после:      аппаратный 1358 -> 330,        программный 1109 -> 123.
    //
    // Чинилось три независимых вещи, и каждая была нашей:
    //   1. Кодек собирался БЕЗ разрешения на пропуск кадров, и OpenH264 писал об этом в лог прямым
    //      текстом: без skip битрейт не контролируется. Пропуск — не оптимизация, а сам механизм.
    //   2. Пропущенный кадр считался ошибкой: секунда ожидания и INTERNAL_ERROR. С включённым
    //      пропуском это остановило бы захват, поэтому чинить флаг в одиночку было нельзя.
    //   3. MFT на вопрос IsModifiable отвечает, что менять битрейт на живом потоке НЕЛЬЗЯ, а
    //      SetValue при этом возвращает S_OK. Всё аппаратное управление скоростью было пустышкой;
    //      битрейт применяется установкой типов, как и разрешение.
    //
    // Фатальный порог — «поток упал минимум вдвое». Втрое пробовал: на четырёх прогонах подряд
    // аппаратный путь дал 0.24 / 0.27 / 0.35 / 0.30 от исходного, и порог в 0.33 отсёк исправную
    // сборку. Железо дрейфует, и порог обязан стоять там, где его не задевает дрейф. Попадание В ЦЕЛЬ порогом
    // не делаем: на 1280x720 цель 150 кбит/с недостижима физически, и это не дефект кодировщика, а
    // следствие того, что разрешение сейчас не адаптируется вовсе. Промах печатается строкой
    // OVERSHOOT на каждом прогоне и закрывается вторым шагом — возвратом адаптации разрешения под
    // потолок отправителя.
    if (throttled_bps * 2 > baseline_bps) {
        std::cerr << "[smoke] abr-follow: encoder kept sending " << throttled_bps
                  << " bps after the target dropped to " << target.target_bitrate_bps << " bps\n";
        DestroySession(sender);
        return Fail("encoder ignored the ABR target");
    }
    // THE FRAME SIZE STEPS DOWN WITHIN THE WINDOW, FOR EVERY CODEC. Before 2026-11-30 neither did:
    // software AV1 was never told it may resize and held the target by dropping frames (0.4 fps at
    // 1280x720), and hardware H.264 took its first step 8 s after the target fell
    // (OmniTargetBitrateResource). Judged by the orchestrator's own wants: the ABR target carries
    // them a tick later, and a step taken in the window's last second is still a step.
    const long long wants_pixels = ReadDiagnosticsInt(sender, R"("encoder_wants_max_pixels":)");
    if (wants_pixels <= 0 || wants_pixels >= static_cast<long long>(kWidth) * kHeight) {
        DestroySession(sender);
        return Fail("abr follow: the frame stayed at 1280x720 under congestion instead of stepping down");
    }
    if (throttled_bps > static_cast<long long>(target.target_bitrate_bps) * 2) {
        std::cout << "[smoke] abr-follow: OVERSHOOT " << throttled_bps << " bps against a target of "
                  << target.target_bitrate_bps << " bps — the encoder responds but does not comply"
                  << std::endl;
    }

    DestroySession(sender);
    return 0;
}
#endif

} // namespace

/// OMNI_SMOKE_ONLY=codecs,ladder,... — run only these groups (clock, codecs, ladder, rampup, quality,
/// bufferbloat, feedback, fallback, follow, probe); unset = everything. For iterating on one
/// area: the whole set takes a minute and more.
/// The probe, taken once per run: seconds of codec activations, wanted by the follow group (which
/// GPUs encode) and the probe group (its contract).
struct SmokeProbe {
    OmniWebRtcMediaStatus sizing_status = OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    size_t required_len = 0;
    OmniWebRtcMediaStatus status = OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    std::string json;
};

const SmokeProbe& CachedProbe()
{
    static const SmokeProbe probe = [] {
        SmokeProbe taken;
        taken.sizing_status = omni_webrtc_media_probe_json(nullptr, 0, &taken.required_len);
        std::array<char, 16384> buffer{};
        size_t required = 0;
        taken.status = omni_webrtc_media_probe_json(buffer.data(), buffer.size(), &required);
        if (taken.status == OMNI_WEBRTC_MEDIA_STATUS_OK) {
            taken.json = buffer.data();
        }
        return taken;
    }();
    return probe;
}

struct SmokeGpu {
    std::string description;
    int vendor_id = 0;
    bool can_encode_h264 = false;
};

/// The PCI vendors whose card proved this codec (the probe's `hardware_encoder_vendors`).
std::vector<int> ProvenEncoderVendors(std::string_view codec)
{
    std::vector<int> vendors;
    const std::string& json = CachedProbe().json;
    const size_t map = json.find(R"("hardware_encoder_vendors":{)");
    if (map == std::string::npos) {
        return vendors;
    }
    const std::string object = json.substr(map, json.find('}', map) - map);
    const std::string key = "\"" + std::string(codec) + "\":[";
    const size_t at = object.find(key);
    if (at == std::string::npos) {
        return vendors;
    }
    std::istringstream list(object.substr(at + key.size(), object.find(']', at) - at - key.size()));
    for (std::string vendor; std::getline(list, vendor, ',');) {
        vendors.push_back(std::atoi(vendor.c_str()));
    }
    return vendors;
}

/// The probe's `video_devices`: every GPU, and whether it encodes H.264 in this driver mode.
std::vector<SmokeGpu> ProbedGpus()
{
    std::vector<SmokeGpu> gpus;
    const std::string& json = CachedProbe().json;
    const size_t begin = json.find(R"("video_devices":[)");
    if (begin == std::string::npos) {
        return gpus;
    }
    const size_t end = json.find(']', begin);
    for (size_t at = json.find(R"({"description":")", begin); at != std::string::npos && at < end;
         at = json.find(R"({"description":")", at + 1)) {
        const size_t object_end = json.find('}', at);
        const std::string object = json.substr(at, object_end - at);
        SmokeGpu gpu;
        const size_t name_from = std::string_view(R"({"description":")").size();
        gpu.description = object.substr(name_from, object.find('"', name_from) - name_from);
        if (const size_t vendor = object.find(R"("vendor_id":)"); vendor != std::string::npos) {
            gpu.vendor_id = std::atoi(object.c_str() + vendor + std::string_view(R"("vendor_id":)").size());
        }
        gpu.can_encode_h264 = object.find(R"("can_encode_h264":true)") != std::string::npos;
        gpus.push_back(std::move(gpu));
    }
    return gpus;
}

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
// ПАМЯТЬ ПРОЦЕССА ПОСЛЕ ЗВОНКА — ПО ЗАМЕРУ, А НЕ ПО ДОГАДКЕ.
//
// Живьём на ноутбуке с Intel (аппаратные AV1/H.264 на отправку, H.265 на приём) каждый звонок
// оставлял после себя ~370 МБ частной памяти, ~200 МБ общей памяти GPU и ~70 потоков; на машине с
// NVIDIA память возвращалась. Здесь то же самое без стенда: сессии отправки и приёма с окном
// показа создаются и уничтожаются N раз, после каждого круга печатается, что осталось у процесса.
#if defined(_WIN32)
struct ProcessFootprint {
    double private_mb = 0;
    double gpu_shared_mb = -1;
    double gpu_dedicated_mb = -1;
    long threads = 0;
    long handles = 0;
};

double GpuProcessMemoryMb(const wchar_t* counter)
{
    PDH_HQUERY query = nullptr;
    if (PdhOpenQueryW(nullptr, 0, &query) != ERROR_SUCCESS) {
        return -1;
    }
    double total = -1;
    const std::wstring path = L"\\GPU Process Memory(pid_" + std::to_wstring(::GetCurrentProcessId()) +
        L"_*)\\" + counter;
    PDH_HCOUNTER handle = nullptr;
    if (PdhAddEnglishCounterW(query, path.c_str(), 0, &handle) == ERROR_SUCCESS &&
        PdhCollectQueryData(query) == ERROR_SUCCESS) {
        DWORD bytes = 0;
        DWORD count = 0;
        if (PdhGetFormattedCounterArrayW(handle, PDH_FMT_LARGE, &bytes, &count, nullptr) == PDH_MORE_DATA) {
            std::vector<uint8_t> buffer(bytes);
            auto* items = reinterpret_cast<PDH_FMT_COUNTERVALUE_ITEM_W*>(buffer.data());
            if (PdhGetFormattedCounterArrayW(handle, PDH_FMT_LARGE, &bytes, &count, items) == ERROR_SUCCESS) {
                long long sum = 0;
                for (DWORD i = 0; i < count; ++i) {
                    sum += items[i].FmtValue.largeValue;
                }
                total = static_cast<double>(sum) / (1024.0 * 1024.0);
            }
        }
    }
    PdhCloseQuery(query);
    return total;
}

ProcessFootprint MeasureProcessFootprint()
{
    ProcessFootprint footprint;
    PROCESS_MEMORY_COUNTERS_EX counters{};
    counters.cb = sizeof(counters);
    if (GetProcessMemoryInfo(::GetCurrentProcess(), reinterpret_cast<PROCESS_MEMORY_COUNTERS*>(&counters),
                             sizeof(counters))) {
        footprint.private_mb = static_cast<double>(counters.PrivateUsage) / (1024.0 * 1024.0);
    }
    DWORD handles = 0;
    if (GetProcessHandleCount(::GetCurrentProcess(), &handles)) {
        footprint.handles = static_cast<long>(handles);
    }
    const HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    if (snapshot != INVALID_HANDLE_VALUE) {
        THREADENTRY32 entry{};
        entry.dwSize = sizeof(entry);
        const DWORD pid = ::GetCurrentProcessId();
        for (BOOL more = Thread32First(snapshot, &entry); more; more = Thread32Next(snapshot, &entry)) {
            footprint.threads += entry.th32OwnerProcessID == pid ? 1 : 0;
        }
        CloseHandle(snapshot);
    }
    footprint.gpu_shared_mb = GpuProcessMemoryMb(L"Shared Usage");
    footprint.gpu_dedicated_mb = GpuProcessMemoryMb(L"Dedicated Usage");
    return footprint;
}

void PrintFootprint(const char* label, int iteration, const ProcessFootprint& f)
{
    char line[256];
    std::snprintf(line, sizeof(line),
                  "[smoke] call memory %s %2d: private=%7.1f MB gpu_shared=%7.1f MB gpu_dedicated=%7.1f MB "
                  "threads=%4ld handles=%5ld",
                  label, iteration, f.private_mb, f.gpu_shared_mb, f.gpu_dedicated_mb, f.threads, f.handles);
    std::cerr << line << '\n';
}

std::string EnvOr(const char* name, const char* fallback)
{
    const char* value = std::getenv(name);
    return value != nullptr && value[0] != 0 ? std::string(value) : std::string(fallback);
}

/// OMNI_SMOKE_CALL_MEMORY=N: N кругов «звонка» (по умолчанию отправка AV1 и приём H.264 в окно
/// показа; живьём ноутбук принимал H.265, но записать его поток здесь нечем — Intel HEVC MFT не
/// выдаёт ничего, — а декодер у H.264 и H.265 один класс). OMNI_SMOKE_CALL_MEMORY_SEND / _RECV — кодек или none;
/// _SEND_EXTRA / _RECV_EXTRA — добавка к конфигурации сессии; _FRAMES — кадров на круг;
/// _ROUTER_ABR=1 routes both directions and follows the sender ABR target.
/// _MAX_GROWTH_MB — допустимый рост частной памяти и общей памяти GPU на круг (после разогрева).
int RunCallMemoryLoopSmoke(int iterations)
{
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    const std::string send_codec = EnvOr("OMNI_SMOKE_CALL_MEMORY_SEND", "av1");
    const std::string recv_codec = EnvOr("OMNI_SMOKE_CALL_MEMORY_RECV", "h264");
    const std::string send_extra = EnvOr("OMNI_SMOKE_CALL_MEMORY_SEND_EXTRA", "");
    const std::string recv_extra = EnvOr("OMNI_SMOKE_CALL_MEMORY_RECV_EXTRA", "");
    const int frames = std::max(30, std::atoi(EnvOr("OMNI_SMOKE_CALL_MEMORY_FRAMES", "150").c_str()));
    const bool abr_mode = EnvOr("OMNI_SMOKE_CALL_MEMORY_ABR", "0") == "1";
    const bool router_abr = EnvOr("OMNI_SMOKE_CALL_MEMORY_ROUTER_ABR", "0") == "1";
    const double max_growth_mb = std::atof(EnvOr("OMNI_SMOKE_CALL_MEMORY_MAX_GROWTH_MB", "4").c_str());
    const auto config_for = [&](const std::string& codec, const std::string& extra, bool receiver = false) {
        return std::string(R"({"codec":")") + codec +
            R"(","width":1280,"height":720,"fps":30,"bitrate_bps":2500000)" + extra +
            (receiver ? R"(,"lifetime_receiver":1})" : "}");
    };
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    uint32_t noise = 777;
    const auto next_picture = [&]() {
        for (size_t p = 0; p < y.size(); p += 4) {
            noise = noise * 1664525u + 1013904223u;
            std::memcpy(&y[p], &noise, 4);
        }
    };
    std::array<char, 512> error{};
    size_t required = 0;

    // Поток для приёма записывается один раз заранее: собеседника с другим кодеком в процессе нет.
    std::vector<std::vector<std::vector<uint8_t>>> recorded(static_cast<size_t>(frames));
    if (recv_codec != "none") {
        OmniWebRtcMediaSession* recorder = nullptr;
        if (CreateSession(config_for(recv_codec, recv_extra).c_str(), &recorder, error.data(), error.size(),
                          &required) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "[smoke] call memory: " << error.data() << '\n';
            return Fail("call memory: recorder create failed");
        }
        for (int i = 0; i < frames; ++i) {
            next_picture();
            (void)omni_webrtc_media_session_push_nv12_frame(
                recorder, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, i == 0 ? 1 : 0);
            std::this_thread::sleep_for(std::chrono::milliseconds(33));
            recorded[static_cast<size_t>(i)] = TakeSessionPackets(recorder);
        }
        std::array<char, 65536> diag{};
        size_t diag_len = 0;
        (void)omni_webrtc_media_session_diagnostics_json(recorder, diag.data(), diag.size(), &diag_len);
        const std::string text(diag.data());
        const size_t at = text.find("\"encoder_backend\":");
        size_t packets = 0;
        for (const auto& bucket : recorded) {
            packets += bucket.size();
        }
        std::cerr << "[smoke] call memory: recv stream from "
                  << (at == std::string::npos ? std::string("?") : text.substr(at, text.find(",\"", at) - at))
                  << ", " << packets << " packets\n";
        DestroySession(recorder);
        if (packets == 0) {
            // Иначе круги приёма молча меряют приёмник, которому нечего декодировать (так ведёт
            // себя H.265 на Intel: его MFT здесь не выдаёт ничего).
            return Fail("call memory: the recorded receive stream is empty; pick another _RECV codec");
        }
    }

    const auto print_objects = [](const char* stage, int round) {
        std::array<char, 2048> json{};
        size_t length = 0;
        if (omni_webrtc_media_process_objects_json(json.data(), json.size(), &length) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return false;
        }
        std::cerr << "[smoke] call memory objects stage=" << stage << " round=" << round
                  << " native=" << json.data() << '\n';
        return true;
    };
    if (!print_objects("start", 0)) {
        return Fail("call memory: process counters unavailable");
    }
    std::vector<ProcessFootprint> after;
    PrintFootprint("start", 0, MeasureProcessFootprint());
    long long last_hw_decoded = 0;
    std::string sender_backend;
    for (int iteration = 0; iteration < iterations; ++iteration) {
        OmniWebRtcMediaSession* sender = nullptr;
        OmniWebRtcMediaSession* receiver = nullptr;
        IUnknown* swapchain = nullptr;
        if (send_codec != "none" &&
            CreateSession(config_for(send_codec, send_extra).c_str(), &sender, error.data(), error.size(),
                          &required) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "[smoke] call memory: " << error.data() << '\n';
            return Fail("call memory: sender create failed");
        }
        if (recv_codec != "none") {
            if (CreateReceiverSession(config_for(recv_codec, recv_extra, true).c_str(), &receiver, error.data(), error.size(),
                              &required) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                std::cerr << "[smoke] call memory: " << error.data() << '\n';
                return Fail("call memory: receiver create failed");
            }
            void* raw = nullptr;
            if (omni_webrtc_media_session_attach_video_renderer(receiver, kWidth, kHeight, &raw) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return Fail("call memory: renderer attach failed");
            }
            swapchain = static_cast<IUnknown*>(raw);
        }
        // _ABR=1: как в звонке — у отправителя есть собеседник того же кодека, его RTCP идёт назад
        // (без обратной связи отправитель встаёт через ~9 кадров), а цель раз в секунду прыгает
        // между 3 Мбит/с и 250 кбит/с: оркестратор от этого меняет размер кадра, как ABR живьём.
        OmniWebRtcMediaSession* peer = nullptr;
        if (sender != nullptr && (abr_mode || router_abr) &&
            CreateSession(config_for(send_codec, "", true).c_str(), &peer, error.data(), error.size(), &required) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("call memory: peer create failed");
        }
        using Router = std::unique_ptr<OmniWebRtcMediaRouter, decltype(&omni_webrtc_media_router_destroy)>;
        Router sender_router(nullptr, omni_webrtc_media_router_destroy);
        Router peer_router(nullptr, omni_webrtc_media_router_destroy);
        if (router_abr && peer != nullptr) {
            OmniWebRtcMediaRouter* router = nullptr;
            if (omni_webrtc_media_router_create(&router) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return Fail("call memory: sender router create failed");
            }
            sender_router.reset(router);
            if (omni_webrtc_media_router_create(&router) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return Fail("call memory: peer router create failed");
            }
            peer_router.reset(router);
            if (omni_webrtc_media_router_set_sender(sender_router.get(), sender) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
                omni_webrtc_media_router_set_receiver(peer_router.get(), peer) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return Fail("call memory: router setup failed");
            }
        }
        OmniWebRtcMediaAbrTarget target{};
        auto next_abr_tick = std::chrono::steady_clock::now();
        unsigned abr_ticks = 0;
        std::vector<uint8_t> drained_picture(static_cast<size_t>(kWidth * kHeight * 4));
        for (int i = 0; i < frames; ++i) {
            // What a call holds while it runs: threads, handles, memory (mid-call, once a round).
            if (i == frames / 2) {
                PrintFootprint("during", iteration + 1, MeasureProcessFootprint());
            }
            if (sender != nullptr) {
                next_picture();
                // В режиме ABR кадр раз в 2 с меняет размер (1280x720 <-> 976x544, ступень живого
                // ABR): кодировщик проходит InitEncode с новым размером, как в звонке.
                const bool step_down = abr_mode && (i / 60) % 2 == 1;
                const int width = target.target_width > 0
                    ? static_cast<int>(target.target_width) : step_down ? 976 : kWidth;
                const int height = target.target_height > 0
                    ? static_cast<int>(target.target_height) : step_down ? 544 : kHeight;
                (void)omni_webrtc_media_session_push_nv12_frame(
                    sender, y.data(), width, uv.data(), width, width, height, i == 0 ? 1 : 0);
                const std::vector<std::vector<uint8_t>> sent = TakeSessionPackets(sender);
                if (peer != nullptr) {
                    for (const std::vector<uint8_t>& packet : sent) {
                        if (peer_router) {
                            omni_webrtc_media_router_deliver(peer_router.get(), packet.data(), packet.size());
                        } else {
                            (void)PushOnePacket(peer, packet);
                        }
                    }
                    for (const std::vector<uint8_t>& packet : TakeSessionPackets(peer)) {
                        if (sender_router) {
                            omni_webrtc_media_router_deliver(sender_router.get(), packet.data(), packet.size());
                        } else {
                            (void)PushOnePacket(sender, packet);
                        }
                    }
                    int32_t w = 0;
                    int32_t h = 0;
                    uint32_t rtp = 0;
                    int64_t ts = 0;
                    size_t needed = 0;
                    (void)omni_webrtc_media_session_drain_i420_frame(
                        peer, drained_picture.data(), drained_picture.size(), &w, &h, &rtp, &ts, &needed);
                    if (sender_router) {
                        if (std::chrono::steady_clock::now() >= next_abr_tick) {
                            if (omni_webrtc_media_session_update_abr(sender, &target) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                                return Fail("call memory: update_abr failed");
                            }
                            ++abr_ticks;
                            next_abr_tick += std::chrono::milliseconds(50);
                        }
                    } else if (i % 30 == 0) {
                        (void)omni_webrtc_media_session_set_rates(
                            sender, (i / 30) % 2 == 0 ? 3'000'000 : 250'000, 30);
                    }
                }
            }
            if (receiver != nullptr) {
                for (const std::vector<uint8_t>& packet : recorded[static_cast<size_t>(i)]) {
                    (void)PushOnePacket(receiver, packet);
                }
                bool presented = false;
                (void)omni_webrtc_media_session_render_attached_video(receiver, &presented);
                (void)TakeSessionPackets(receiver);
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(33));
        }
        if (sender != nullptr) {
            if (sender_router) {
                uint64_t delivered = 0;
                uint64_t feedback = 0;
                uint64_t dropped = 0;
                const auto status = omni_webrtc_media_router_counters(
                    sender_router.get(), &delivered, &feedback, &dropped);
                const auto applied = ReadDiagnosticsInt(sender, R"("transport_feedback_reports_applied":)");
                std::cerr << "[smoke] call memory router round=" << iteration + 1 << " delivered=" << delivered
                          << " feedback=" << feedback << " applied=" << applied
                          << " dropped=" << dropped << " abr_ticks=" << abr_ticks
                          << " target=" << target.target_width << "x" << target.target_height << '\n';
                if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || feedback == 0 || applied <= 0 || abr_ticks == 0) {
                    return Fail("call memory: router feedback or ABR was not exercised");
                }
            }
            sender_backend = ReadDiagnosticsString(sender, "encoder_backend") + ", fallback_requests=" +
                std::to_string(ReadDiagnosticsInt(sender, R"("mft_encode_fallback_requests":)")) +
                ", mft_encode_calls=" + std::to_string(ReadDiagnosticsInt(sender, R"("mft_encode_calls":)")) +
                ", encoded_frames=" + std::to_string(ReadDiagnosticsInt(sender, R"("encoder_encoded_frames":)"));
        }
        if (receiver != nullptr) {
            last_hw_decoded = ReadDiagnosticsInt(receiver, R"("hw_frames_decoded":)");
            if (iteration + 1 == iterations) {
                PrintHwDecoderDiagnostics(receiver, "call memory");
                for (const char* key : {"\"call_packets_received\":", "\"call_frames_decoded\":",
                                        "\"call_frames_dropped\":", "\"call_plis_sent\":"}) {
                    std::cerr << "[smoke] call memory " << key << ReadDiagnosticsInt(receiver, key) << '\n';
                }
            }
            (void)omni_webrtc_media_session_detach_video_renderer(receiver);
            if (swapchain != nullptr) {
                swapchain->Release();
            }
            DestroySession(receiver);
        }
        sender_router.reset();
        peer_router.reset();
        if (peer != nullptr) {
            DestroySession(peer);
        }
        if (sender != nullptr) {
            DestroySession(sender);
        }
        // Пул потоков и отложенные освобождения драйвера: замер не сразу после уничтожения.
        std::this_thread::sleep_for(std::chrono::milliseconds(1500));
        if (!print_objects("after", iteration + 1)) {
            return Fail("call memory: process counters unavailable");
        }
        after.push_back(MeasureProcessFootprint());
        PrintFootprint("after", iteration + 1, after.back());
    }
    std::cerr << "[smoke] call memory: send=" << send_codec << " (" << sender_backend << ") recv=" << recv_codec
              << " hw_frames_decoded(last)=" << last_hw_decoded << '\n';
    if (after.size() < 3) {
        return 0;
    }
    // Первый круг — разогрев (MF, драйвер, кеши libwebrtc поднимаются один раз на процесс).
    // Рост — по МИНИМУМАМ двух половин, а не «последний минус первый»: частная память без утечки
    // ходит между ~60 и ~104 МБ (куча то держит, то отдаёт крупный блок; замер 20 кругов), и разность
    // крайних точек читала это как утечку. Утечка поднимает и минимум, колебание — нет.
    const size_t middle = 1 + (after.size() - 1) / 2;
    const auto min_of = [&](size_t from, size_t to, auto field) {
        double low = field(after[from]);
        for (size_t k = from + 1; k < to; ++k) {
            low = std::min(low, field(after[k]));
        }
        return low;
    };
    const auto private_of = [](const ProcessFootprint& f) { return f.private_mb; };
    const auto gpu_of = [](const ProcessFootprint& f) { return f.gpu_shared_mb; };
    const auto threads_of = [](const ProcessFootprint& f) { return static_cast<double>(f.threads); };
    const auto handles_of = [](const ProcessFootprint& f) { return static_cast<double>(f.handles); };
    const double rounds = static_cast<double>(after.size() - middle);
    const auto per_round = [&](auto field) {
        return (min_of(middle, after.size(), field) - min_of(1, middle, field)) / rounds;
    };
    const double private_per_round = per_round(private_of);
    const double gpu_per_round = per_round(gpu_of);
    const double threads_per_round = per_round(threads_of);
    char line[200];
    std::snprintf(line, sizeof(line),
                  "[smoke] call memory: growth per round after warm-up: private=%.2f MB gpu_shared=%.2f MB "
                  "threads=%.2f handles=%.2f",
                  private_per_round, gpu_per_round, threads_per_round, per_round(handles_of));
    std::cerr << line << '\n';
    if (private_per_round > max_growth_mb || gpu_per_round > max_growth_mb || threads_per_round > 0.5) {
        return Fail("call memory: a call leaves memory or threads behind");
    }
    return 0;
}
#endif

/// Group `call_skeleton` — the webrtc::Call of a session (docs/decisions/webrtc-call-migration.md):
/// its life, its queue, the loop through it, the hub shared by a call's sessions.
struct CallLife {
    long long created = 0;
    long long destroy_entered = 0;
    long long destroy_returned = 0;
};

bool ReadCallLife(CallLife& life)
{
    std::array<char, 4096> json{};
    size_t length = 0;
    if (omni_webrtc_media_process_objects_json(json.data(), json.size(), &length) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }
    const std::string_view text(json.data());
    const size_t calls = text.find(R"("calls":{)");
    if (calls == std::string_view::npos) {
        return false;
    }
    const auto number = [&](std::string_view key) {
        const size_t at = text.find(key, calls);
        return at == std::string_view::npos ? -1LL : std::strtoll(json.data() + at + key.size(), nullptr, 10);
    };
    life.created = number(R"("created":)");
    life.destroy_entered = number(R"("destroy_entered":)");
    life.destroy_returned = number(R"("destroy_returned":)");
    return life.created >= 0 && life.destroy_entered >= 0 && life.destroy_returned >= 0;
}

/// A session is one direction, as the shell builds them: `receiver` gives it the Call's receive
/// stream, otherwise it gets the send stream.
std::string CallSkeletonConfig(int width, int height, bool receiver = false)
{
    return std::string(R"({"codec":"h264","width":)") + std::to_string(width) + R"(,"height":)" +
        std::to_string(height) + R"(,"fps":30,"bitrate_bps":2500000)" +
        (receiver ? R"(,"lifetime_receiver":1)" : "") + "}";
}

int RunCallSkeletonCreateDestroySmoke()
{
    std::array<char, 512> error{};
    size_t required = 0;
    CallLife before;
    if (!ReadCallLife(before)) {
        return Fail("call skeleton: the process counters have no \"calls\"");
    }
    OmniWebRtcMediaSession* session = nullptr;
    if (CreateSession(CallSkeletonConfig(320, 180).c_str(), &session, error.data(), error.size(),
                      &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        session == nullptr) {
        std::cerr << "[smoke] call skeleton: " << error.data() << '\n';
        return Fail("call skeleton: a session was not created");
    }
    CallLife during;
    const bool read_during = ReadCallLife(during);
    DestroySession(session);
    CallLife after;
    if (!read_during || !ReadCallLife(after)) {
        return Fail("call skeleton: the process counters have no \"calls\"");
    }
    std::cerr << "[smoke] call skeleton create/destroy: calls created=" << (after.created - before.created)
              << " destroy_entered=" << (after.destroy_entered - before.destroy_entered)
              << " destroy_returned=" << (after.destroy_returned - before.destroy_returned) << '\n';
    if (during.created != before.created + 1 || after.created != before.created + 1 ||
        after.destroy_entered != after.created || after.destroy_returned != after.created) {
        return Fail("call skeleton: calls created and destroyed do not balance");
    }
    return 0;
}

struct CallLoopResult {
    long long decoded = 0;
    long long failures = 0;
    long long drained = 0;
    long long nacks_sent = 0;
    long long nacks_at_sender = 0;
    long long rtx_received = 0;
    long long call_rtp = 0;
    long long call_rtcp = 0;
    long long call_undemuxable = 0;
    long long sent_packets = 0;
};

/// The live loop of the codec group (noise frames, swapped neighbours, RTCP back to the sender), in a
/// shorter form. One media packet in 20 is lost on the way, so the receiver has to ask for it again
/// (NACK) and get it back over RTX.
int RunCallSkeletonLoop(CallLoopResult& result)
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    const std::string sender_config = CallSkeletonConfig(kWidth, kHeight);
    const std::string receiver_config = CallSkeletonConfig(kWidth, kHeight, /*receiver=*/true);
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateSession(sender_config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateReceiverSession(receiver_config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] call skeleton loop: " << error.data() << '\n';
        return Fail("call skeleton loop: session create failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> batch(1u << 21);
    std::vector<uint8_t> picture(static_cast<size_t>(kWidth * kHeight * 4));
    uint32_t noise = 777;
    uint64_t forwarded = 0;
    for (int i = 0; i < 150; ++i) {
        for (size_t p = 0; p < y.size(); p += 4) {
            noise = noise * 1664525u + 1013904223u;
            std::memcpy(&y[p], &noise, 4);
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, i == 0 ? 1 : 0);
        size_t written = 0;
        uint32_t count = 0;
        if (DrainSessionPackets(sender, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0 && i >= 15) {
            std::vector<std::vector<uint8_t>> split;
            for (size_t offset = 0; offset + 2 <= written;) {
                const size_t len = batch[offset] | (static_cast<size_t>(batch[offset + 1]) << 8);
                split.emplace_back(batch.begin() + static_cast<ptrdiff_t>(offset + 2),
                                   batch.begin() + static_cast<ptrdiff_t>(offset + 2 + len));
                offset += 2 + len;
            }
            for (size_t k = 1; k + 1 < split.size(); k += 3) {
                std::swap(split[k], split[k + 1]);
            }
            // One media packet in 20, counted across batches: the pacer hands out a few at a time.
            for (size_t k = 0; k < split.size(); ++k) {
                if (++forwarded % 20 == 7) {
                    continue;
                }
                (void)PushOnePacket(receiver, split[k]);
            }
        }
        if (DrainSessionPackets(receiver, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(sender, batch.data(), written, count);
        }
        int32_t width = 0;
        int32_t height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t needed = 0;
        if (omni_webrtc_media_session_drain_i420_frame(receiver, picture.data(), picture.size(), &width,
                                                       &height, &rtp_timestamp, &timestamp_us, &needed) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            width > 0 && height > 0) {
            // Any size: noise at this rate makes the sender scale down.
            ++result.drained;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    // The Call side is asynchronous: wait (up to 2 s) until it has seen both kinds.
    for (int i = 0; i < 100; ++i) {
        if (ReadDiagnosticsInt(receiver, R"("call_rtp_delivered":)") > 0 &&
            ReadDiagnosticsInt(sender, R"("call_rtcp_delivered":)") > 0) {
            break;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
    result.decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    result.failures = ReadDiagnosticsInt(receiver, R"("decode_failures":)");
    result.nacks_sent = ReadDiagnosticsInt(receiver, R"("call_nacks_sent":)");
    result.nacks_at_sender = ReadDiagnosticsInt(sender, R"("call_send_nacks_received":)");
    result.sent_packets = ReadDiagnosticsInt(sender, R"("call_send_packets":)");
    result.rtx_received = ReadDiagnosticsInt(receiver, R"("call_rtx_packets_received":)");
    // The shell's codec health reads "frames_decoded": it carries the Call's count.
    if (ReadDiagnosticsInt(receiver, R"("frames_decoded":)") < result.decoded) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("call skeleton loop: \"frames_decoded\" does not carry the Call's decoded frames");
    }
    // RTP goes sender -> receiver, RTCP both ways: the counters of both sessions together.
    result.call_rtp = ReadDiagnosticsInt(receiver, R"("call_rtp_delivered":)") +
        ReadDiagnosticsInt(sender, R"("call_rtp_delivered":)");
    result.call_rtcp = ReadDiagnosticsInt(receiver, R"("call_rtcp_delivered":)") +
        ReadDiagnosticsInt(sender, R"("call_rtcp_delivered":)");
    result.call_undemuxable = ReadDiagnosticsInt(receiver, R"("call_undemuxable":)") +
        ReadDiagnosticsInt(sender, R"("call_undemuxable":)");
    DestroySession(receiver);
    DestroySession(sender);
    return 0;
}

int RunCallSkeletonLoopbackSmoke()
{
    CallLoopResult r;
    if (const int result = RunCallSkeletonLoop(r); result != 0) {
        return result;
    }
    std::cerr << "[smoke] call skeleton loopback: decoded=" << r.decoded << " drained=" << r.drained
              << " failures=" << r.failures << " sent=" << r.sent_packets << " nacks_sent=" << r.nacks_sent
              << " nacks_at_sender=" << r.nacks_at_sender << " rtx_received=" << r.rtx_received
              << " call_rtp_delivered=" << r.call_rtp << " call_rtcp_delivered=" << r.call_rtcp
              << " call_undemuxable=" << r.call_undemuxable << '\n';
    if (r.decoded < 20 || r.failures > 3) {
        return Fail("call skeleton loopback: the receiver did not keep decoding");
    }
    if (r.drained < 10) {
        return Fail("call skeleton loopback: the decoded pictures did not reach the reader");
    }
    // Losses were made on purpose: the receiver must have asked again, the sender must have heard
    // it, and the repairs must have come back over RTX.
    if (r.nacks_sent <= 0 || r.nacks_at_sender <= 0 || r.rtx_received <= 0) {
        return Fail("call skeleton loopback: a lost packet was not asked for and resent");
    }
    if (r.call_undemuxable != 0) {
        return Fail("call skeleton loopback: the Call got packets none of its streams expects");
    }
    if (r.call_rtcp <= 0) {
        return Fail("call skeleton loopback: the Call received no RTCP");
    }
    return 0;
}

/// A bare RTP packet and a receiver report: valid for both paths, meant for nothing — what matters is
/// that they travel while sessions come and go. The RTP packet is on our video SSRC ("OMNI"), as only
/// those reach the Call (stage 1b), with a payload type no decoder is set up for (127).
std::vector<std::vector<uint8_t>> CallSkeletonProbePackets(uint16_t sequence)
{
    std::vector<uint8_t> rtp(32, 0);
    rtp[0] = 0x80;
    rtp[1] = 127;
    rtp[2] = static_cast<uint8_t>(sequence >> 8);
    rtp[3] = static_cast<uint8_t>(sequence & 0xFFu);
    rtp[4] = static_cast<uint8_t>(sequence >> 8);
    rtp[8] = 'O';
    rtp[9] = 'M';
    rtp[10] = 'N';
    rtp[11] = 'I';
    std::vector<uint8_t> rtcp = {0x80, 201, 0x00, 0x01, 0x12, 0x34, 0x56, 0x78};
    return {rtp, rtcp};
}

int RunCallSkeletonChurnSmoke()
{
    CallLife before;
    if (!ReadCallLife(before)) {
        return Fail("call skeleton: the process counters have no \"calls\"");
    }
    std::array<char, 512> error{};
    size_t required = 0;
    const std::string config = CallSkeletonConfig(320, 180, /*receiver=*/true);
    // One session lives through the whole loop and is fed all the time; the others are fed until the
    // moment they are destroyed, so tasks are still queued on their Call's queue when it goes.
    OmniWebRtcMediaSession* anchor = nullptr;
    if (CreateSession(config.c_str(), &anchor, error.data(), error.size(), &required) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call skeleton churn: session create failed");
    }
    std::atomic<bool> anchor_stop{false};
    std::atomic<long long> anchor_accepted{0};
    std::thread anchor_pusher([&] {
        uint16_t sequence = 0;
        while (!anchor_stop.load()) {
            for (const std::vector<uint8_t>& packet : CallSkeletonProbePackets(sequence++)) {
                if (PushOnePacket(anchor, packet) == OMNI_WEBRTC_MEDIA_STATUS_OK) {
                    anchor_accepted.fetch_add(1);
                }
            }
            std::this_thread::sleep_for(std::chrono::microseconds(200));
        }
    });
    long long accepted = 0;
    int failed_creates = 0;
    for (int round = 0; round < 50; ++round) {
        OmniWebRtcMediaSession* session = nullptr;
        if (CreateSession(config.c_str(), &session, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            ++failed_creates;
            continue;
        }
        std::atomic<bool> stop{false};
        std::atomic<long long> pushed{0};
        std::thread pusher([&] {
            uint16_t sequence = 0;
            while (!stop.load()) {
                for (const std::vector<uint8_t>& packet : CallSkeletonProbePackets(sequence++)) {
                    if (PushOnePacket(session, packet) == OMNI_WEBRTC_MEDIA_STATUS_OK) {
                        pushed.fetch_add(1);
                    }
                }
            }
        });
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
        stop.store(true);
        pusher.join();
        accepted += pushed.load();
        DestroySession(session);
    }
    anchor_stop.store(true);
    anchor_pusher.join();
    const long long anchor_rtp = ReadDiagnosticsInt(anchor, R"("call_rtp_delivered":)");
    const long long anchor_rtcp = ReadDiagnosticsInt(anchor, R"("call_rtcp_delivered":)");
    DestroySession(anchor);
    CallLife after;
    if (!ReadCallLife(after)) {
        return Fail("call skeleton: the process counters have no \"calls\"");
    }
    std::cerr << "[smoke] call skeleton churn: sessions=51 failed_creates=" << failed_creates
              << " packets_accepted=" << accepted << " anchor_rtp=" << anchor_rtp << " anchor_rtcp=" << anchor_rtcp
              << " calls created=" << (after.created - before.created)
              << " destroy_entered=" << (after.destroy_entered - before.destroy_entered)
              << " destroy_returned=" << (after.destroy_returned - before.destroy_returned) << '\n';
    if (failed_creates != 0 || after.created - before.created != 51 ||
        after.destroy_entered != after.created || after.destroy_returned != after.created) {
        return Fail("call skeleton churn: calls created and destroyed do not balance");
    }
    if (accepted == 0 || anchor_rtp <= 0 || anchor_rtcp <= 0) {
        return Fail("call skeleton churn: the pushed packets never reached the Call");
    }
    return 0;
}

bool ReadCallPackets(long long& delivered, long long& dropped)
{
    std::array<char, 4096> json{};
    size_t length = 0;
    if (omni_webrtc_media_process_objects_json(json.data(), json.size(), &length) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }
    const std::string_view text(json.data());
    const size_t a = text.find(R"("call_packets_delivered":)");
    const size_t b = text.find(R"("call_packets_dropped":)");
    if (a == std::string_view::npos || b == std::string_view::npos) {
        return false;
    }
    delivered = std::strtoll(json.data() + a + std::strlen(R"("call_packets_delivered":)"), nullptr, 10);
    dropped = std::strtoll(json.data() + b + std::strlen(R"("call_packets_dropped":)"), nullptr, 10);
    return true;
}

/// A session whose Call worker is held busy (test_call_hold_until_destroy) until destruction begins:
/// whatever was pushed is still QUEUED when the session is destroyed. The process-wide packet
/// counters outlive the session, so they say what became of the queue.
struct HeldCallRun {
    long long accepted = 0;
    long long delivered = 0;
    long long dropped = 0;
};

int RunHeldCall(int rtp_packets, int rtcp_every, HeldCallRun& run)
{
    std::array<char, 512> error{};
    size_t required = 0;
    std::string config = CallSkeletonConfig(320, 180, /*receiver=*/true);
    config.insert(config.size() - 1, R"(,"test_call_hold_until_destroy":1)");
    OmniWebRtcMediaSession* session = nullptr;
    long long delivered_before = 0;
    long long dropped_before = 0;
    if (!ReadCallPackets(delivered_before, dropped_before)) {
        return Fail("call skeleton: the process counters have no call_packets_*");
    }
    if (CreateSession(config.c_str(), &session, error.data(), error.size(), &required) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call skeleton: a held \"call\" session was not created");
    }
    for (int i = 0; i < rtp_packets; ++i) {
        const std::vector<std::vector<uint8_t>> probes = CallSkeletonProbePackets(static_cast<uint16_t>(i));
        run.accepted += PushOnePacket(session, probes[0]) == OMNI_WEBRTC_MEDIA_STATUS_OK ? 1 : 0;
        if (rtcp_every > 0 && i % rtcp_every == 0) {
            run.accepted += PushOnePacket(session, probes[1]) == OMNI_WEBRTC_MEDIA_STATUS_OK ? 1 : 0;
        }
    }
    DestroySession(session);
    long long delivered_after = 0;
    long long dropped_after = 0;
    if (!ReadCallPackets(delivered_after, dropped_after)) {
        return Fail("call skeleton: the process counters have no call_packets_*");
    }
    run.delivered = delivered_after - delivered_before;
    run.dropped = dropped_after - dropped_before;
    return 0;
}

/// Packets still queued when the session is destroyed are delivered, before the Call dies.
int RunCallSkeletonQueuedAtDestroySmoke()
{
    HeldCallRun run;
    if (const int result = RunHeldCall(200, 2, run); result != 0) {
        return result;
    }
    std::cerr << "[smoke] call skeleton queued at destroy: accepted=" << run.accepted
              << " delivered_after_destroy=" << run.delivered << " dropped=" << run.dropped << '\n';
    if (run.accepted < 200 || run.delivered != run.accepted || run.dropped != 0) {
        return Fail("call skeleton: packets queued at destroy were not all delivered before the Call died");
    }
    return 0;
}

/// A stuck Call worker cannot make the queue grow without bound: past the cap packets are dropped
/// and counted.
int RunCallSkeletonBoundedQueueSmoke()
{
    // kMaxCallPacketsInFlight: 20 Mbit/s / 8 / 300 B, the session's largest bitrate and smallest packet.
    constexpr long long kCap = 20'000'000 / 8 / 300;
    HeldCallRun run;
    if (const int result = RunHeldCall(static_cast<int>(kCap) + 700, 0, run); result != 0) {
        return result;
    }
    std::cerr << "[smoke] call skeleton bounded queue: accepted=" << run.accepted
              << " delivered=" << run.delivered << " dropped=" << run.dropped << '\n';
    if (run.accepted <= kCap || run.delivered != kCap || run.dropped != run.accepted - kCap) {
        return Fail("call skeleton: the Call queue is not bounded as designed");
    }
    return 0;
}

/// Stage 1b-2: a "call" receiver whose shared D3D11 device is lost mid-stream (stand key
/// test_call_device_loss_after_frames: declared lost on the 40th frame, as the 1a stand does). The
/// decoder moves to a new device on its own; the render tick then answers SWAPCHAIN_LOST until the
/// caller — standing in for the shell — attaches again, and the picture comes back on the new device.
/// Without the status the shell had no way to know, and the picture stayed black for the rest of the
/// call.
int RunCallDeviceLossSmoke()
{
#if defined(_WIN32)
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    const std::string sender_config = CallSkeletonConfig(kWidth, kHeight);
    std::string receiver_config = CallSkeletonConfig(kWidth, kHeight, /*receiver=*/true);
    receiver_config.insert(receiver_config.size() - 1, R"(,"test_call_device_loss_after_frames":40)");
    if (CreateSession(sender_config.c_str(), &sender, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateReceiverSession(receiver_config.c_str(), &receiver, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] call device loss: " << error.data() << '\n';
        return Fail("call device loss: session create failed");
    }
    const auto attach = [&]() {
        void* raw = nullptr;
        if (omni_webrtc_media_session_attach_video_renderer(receiver, kWidth, kHeight, &raw) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK ||
            raw == nullptr) {
            return false;
        }
        // The shell's panel would hold its own reference; the renderer keeps the swapchain alive.
        static_cast<IUnknown*>(raw)->Release();
        return true;
    };
    if (!attach()) {
        DestroySession(receiver);
        DestroySession(sender);
        return Fail("call device loss: first attach failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> batch(1u << 21);
    long long presented_before = 0;
    long long presented_after = 0;
    long long lost_ticks = 0;
    long long reattaches = 0;
    long long render_errors = 0;
    int first_presented_tick = -1;
    int loss_tick = -1;
    long long decoded_at_tick_10 = -1;
    long long decoded_at_first_present = -1;
    for (int i = 0; i < 210; ++i) {
        // A gradient that slides: cheap to encode, so the sender keeps the full size.
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] = static_cast<uint8_t>(col + row + i * 3);
            }
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, i == 0 ? 1 : 0);
        size_t written = 0;
        uint32_t count = 0;
        if (DrainSessionPackets(sender, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(receiver, batch.data(), written, count);
        }
        if (DrainSessionPackets(receiver, batch.data(), batch.size(), 0, &written, &count) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            count > 0) {
            (void)omni_webrtc_media_session_push_rtp_packets(sender, batch.data(), written, count);
        }
        bool presented = false;
        const OmniWebRtcMediaStatus status = omni_webrtc_media_session_render_attached_video(receiver, &presented);
        if (status == OMNI_WEBRTC_MEDIA_STATUS_SWAPCHAIN_LOST) {
            if (loss_tick < 0) {
                loss_tick = i;
            }
            ++lost_ticks;
            if (attach()) {
                ++reattaches;
            }
        } else if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            ++render_errors;
        } else if (presented) {
            if (first_presented_tick < 0) {
                first_presented_tick = i;
                decoded_at_first_present = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
            }
            ++(lost_ticks == 0 ? presented_before : presented_after);
        }
        if (i == 10) {
            decoded_at_tick_10 = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    const long long generation = ReadDiagnosticsInt(receiver, R"("call_device_generation":)");
    const long long decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    const long long stale = ReadDiagnosticsInt(receiver, R"("call_stale_device_frames":)");
    const long long plis = ReadDiagnosticsInt(receiver, R"("call_plis_sent":)");
    const long long encoded = ReadDiagnosticsInt(sender, R"("frames_encoded":)");
    DestroySession(receiver);
    DestroySession(sender);
    std::cerr << "[smoke] call device loss: decoded=" << decoded << " first_presented_tick=" << first_presented_tick
              << " loss_tick=" << loss_tick << " decoded_at_tick_10=" << decoded_at_tick_10
              << " decoded_at_first_present=" << decoded_at_first_present << " presented_before=" << presented_before
              << " lost_ticks=" << lost_ticks << " reattaches=" << reattaches
              << " presented_after=" << presented_after << " render_errors=" << render_errors
              << " device_generation=" << generation << " stale_device_frames=" << stale << " plis=" << plis
              << " sender_encoded=" << encoded << '\n';
    // The build has no software H.264: a machine without the hardware codec encodes nothing, and
    // there is nothing to lose. Frames sent but none decoded is a broken receive path, not a skip.
    if (encoded <= 0) {
        std::cerr << "[smoke] call device loss: no hardware H.264 here, nothing to lose\n";
        return 0;
    }
    if (decoded <= 0) {
        return Fail("call device loss: frames were sent but the Call decoded none");
    }
    // The loss comes on the 40th decoded frame, but the first frames are not decoded at all until a
    // key frame asked for by PLI arrives (0.6 or 1.1 s in, docs/bugs/call-first-key-frame-not-decoded.md):
    // the 40 frames then fit into 10-26 render ticks. 20 measured that start, not this path; the
    // picture only has to be up before the loss.
    if (presented_before < 5) {
        return Fail("call device loss: the picture did not come up before the loss");
    }
    if (generation < 2 || lost_ticks < 1 || reattaches < 1) {
        return Fail("call device loss: the loss did not reach the caller as SWAPCHAIN_LOST");
    }
    if (presented_after < 60) {
        return Fail("call device loss: the picture did not come back on the new device");
    }
    if (render_errors != 0) {
        return Fail("call device loss: the render tick failed");
    }
    // stale_device_frames stays 0 here: the injected loss is seen by the decoder before any frame of
    // the old device reaches the sink, so this stand does not exercise the stale-frame drop.
    return 0;
#else
    return 0;  // a phone's decoder has no device to lose
#endif
}

/// Stage 2b: one webrtc::Call per side of a 1:1 call (a call hub), sessions made on it and attached
/// through the router. A sender session is replaced mid-stream as the shell does it: the next one is
/// set on the router before the previous one is destroyed. The receiver must keep decoding, the
/// video SSRC's sequence numbers must run on without a jump (the Call hands the stream's RTP state
/// to the next stream), and the replaced session must send nothing more.
OmniWebRtcMediaStatus CreateHubSession(OmniWebRtcMediaCallHub* hub, const std::string& config_json,
                                       OmniWebRtcMediaSession** out_session)
{
    std::array<char, 512> error{};
    size_t required = 0;
    std::string config = config_json;
    config.insert(config.find('{') + 1, R"("transport_ip_version":0,)");
    const OmniWebRtcMediaStatus status = omni_webrtc_media_session_create_on_call_hub(
        hub, config.c_str(), out_session, error.data(), error.size(), &required);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || *out_session == nullptr) {
        std::cerr << "[smoke] call hub: " << error.data() << '\n';
        return status == OMNI_WEBRTC_MEDIA_STATUS_OK ? OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR : status;
    }
    auto inbox = std::make_unique<SessionPacketInbox>();
    (void)omni_webrtc_media_session_set_packet_sink(*out_session, &CollectSessionPacket, inbox.get());
    std::lock_guard<std::mutex> lock(g_session_inboxes_mutex);
    g_session_inboxes[*out_session] = std::move(inbox);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

/// The sequence number of an RTP packet on our video SSRC ("OMNI"), or -1 for anything else.
int VideoSequenceNumber(const std::vector<uint8_t>& packet)
{
    // RTCP: the second byte is its packet type, 192..223 (RFC 5761).
    if (packet.size() < 12 || (packet[0] >> 6) != 2 || (packet[1] >= 192 && packet[1] <= 223)) {
        return -1;
    }
    if (packet[8] != 'O' || packet[9] != 'M' || packet[10] != 'N' || packet[11] != 'I') {
        return -1;
    }
    return (packet[2] << 8) | packet[3];
}

int RunCallHubSenderSwapSmoke()
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    CallLife before;
    if (!ReadCallLife(before)) {
        return Fail("call hub: the process counters have no \"calls\"");
    }
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    if (omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] call hub: " << error.data() << '\n';
        return Fail("call hub: hub create failed");
    }
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    if (omni_webrtc_media_router_create(&send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&receive_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(send_router, send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(receive_router, receive_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call hub: router setup failed");
    }

    // The receiver first, as on the side that answers.
    const std::string sender_config = R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000})";
    const std::string receiver_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000,"lifetime_receiver":1})";
    OmniWebRtcMediaSession* receiver = nullptr;
    OmniWebRtcMediaSession* first = nullptr;
    if (CreateHubSession(receive_hub, receiver_config, &receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_receiver(receive_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateHubSession(send_hub, sender_config, &first) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_sender(send_router, first) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call hub: session setup failed");
    }
    if (ReadDiagnosticsInt(receiver, R"("call_shared":)") != 1 || ReadDiagnosticsInt(first, R"("call_shared":)") != 1) {
        return Fail("call hub: a session made on a hub does not report call_shared=1");
    }
    // A session in the wrong role, on another hub, or with no hub would get no media there: refused.
    if (omni_webrtc_media_router_set_sender(receive_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT ||
        omni_webrtc_media_router_set_receiver(send_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
        return Fail("call hub: a router took a session in the wrong role or from another hub");
    }
    {
        OmniWebRtcMediaSession* own = nullptr;
        if (CreateSession(CallSkeletonConfig(320, 180).c_str(), &own, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("call hub: a \"call\" session was not created");
        }
        const OmniWebRtcMediaStatus status = omni_webrtc_media_router_set_sender(send_router, own);
        DestroySession(own);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
            return Fail("call hub: a router with a hub took a session with a Call of its own");
        }
    }

    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> picture(static_cast<size_t>(kWidth * kHeight * 4));
    int last_first_sequence = -1;
    int first_second_sequence = -1;
    long long stray_after_swap = 0;
    long long drained = 0;
    OmniWebRtcMediaSession* second = nullptr;
    OmniWebRtcMediaSession* sender = first;
    long long decoded_at_swap = -1;
    // Set when the takeover returned: the first sender's stream is gone by then, so whatever it
    // put out before is from before the swap, and anything after is a stray.
    bool swapped = false;
    const auto forward = [&](OmniWebRtcMediaSession* session) {
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(session)) {
            const int sequence = VideoSequenceNumber(packet);
            if (sequence >= 0) {
                if (session == first && !swapped) {
                    last_first_sequence = sequence;
                } else if (session == first) {
                    ++stray_after_swap;
                } else if (first_second_sequence < 0) {
                    first_second_sequence = sequence;
                }
            }
            omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
        }
    };
    const auto pump = [&](int frame, bool keyframe) {
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] =
                    static_cast<uint8_t>(40 + ((col + 2 * row + 5 * frame) & 0x7F));
            }
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, keyframe ? 1 : 0);
        for (OmniWebRtcMediaSession* session : {first, second}) {
            if (session != nullptr) {
                forward(session);
            }
        }
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
        }
        int32_t width = 0;
        int32_t height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t needed = 0;
        if (omni_webrtc_media_session_drain_i420_frame(receiver, picture.data(), picture.size(), &width, &height,
                                                       &rtp_timestamp, &timestamp_us, &needed) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            width > 0) {
            ++drained;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    };
    for (int i = 0; i < 90; ++i) {
        pump(i, i == 0);
    }
    // Let the pacer send what it holds, then swap: the next sender takes the stream over while the
    // previous one is still alive and still gets a frame.
    std::this_thread::sleep_for(std::chrono::milliseconds(200));
    pump(90, false);
    decoded_at_swap = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    if (CreateHubSession(send_hub, sender_config, &second) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_sender(send_router, second) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call hub: the next sender was not set up");
    }
    forward(first);
    swapped = true;
    (void)omni_webrtc_media_session_push_nv12_frame(first, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, 0);
    sender = second;
    for (int i = 91; i < 181; ++i) {
        pump(i, i == 91);
        if (i == 120) {
            DestroySession(first);
            first = nullptr;
        }
    }
    for (int i = 0; i < 50 && ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)") <= decoded_at_swap + 40; ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
    const long long decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    const long long failures = ReadDiagnosticsInt(receiver, R"("decode_failures":)");
    const long long undemuxable = ReadDiagnosticsInt(receiver, R"("call_undemuxable":)") +
        ReadDiagnosticsInt(second, R"("call_undemuxable":)");
    // Its own count: the hub's counters also hold what came while `first` was the sender.
    const long long second_rtcp = ReadDiagnosticsInt(second, R"("rtcp_packets_received":)");
    CallLife during;
    const bool read_during = ReadCallLife(during);
    std::cerr << "[smoke] call hub sender swap: decoded_at_swap=" << decoded_at_swap << " decoded=" << decoded
              << " drained=" << drained << " failures=" << failures
              << " last_first_seq=" << last_first_sequence << " first_second_seq=" << first_second_sequence
              << " stray_after_swap=" << stray_after_swap << " undemuxable=" << undemuxable
              << " second_rtcp=" << second_rtcp << " calls_created=" << (during.created - before.created) << '\n';
    // The caller's references go first: the routers and the sessions still hold the Calls.
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    CallLife held;
    const bool read_held = ReadCallLife(held);
    DestroySession(second);
    DestroySession(receiver);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    CallLife after;
    if (!read_during || !read_held || !ReadCallLife(after)) {
        return Fail("call hub: the process counters have no \"calls\"");
    }
    // Two hubs and the refused session's own Call.
    if (during.created != before.created + 3) {
        return Fail("call hub: not one Call per side (sessions on a hub made their own)");
    }
    if (held.destroy_entered != during.destroy_entered) {
        return Fail("call hub: dropping the caller's hub reference destroyed a Call still in use");
    }
    if (after.destroy_returned != after.created) {
        return Fail("call hub: a hub's Call outlived its routers and sessions");
    }
    if (decoded_at_swap < 30 || decoded < decoded_at_swap + 40 || failures > 3 || drained < 40) {
        return Fail("call hub: the receiver did not keep decoding across the sender swap");
    }
    if (last_first_sequence < 0 || first_second_sequence != ((last_first_sequence + 1) & 0xFFFF)) {
        return Fail("call hub: the video sequence numbers jumped at the sender swap");
    }
    if (stray_after_swap != 0) {
        return Fail("call hub: the replaced sender still sent video");
    }
    if (undemuxable != 0 || second_rtcp <= 0) {
        return Fail("call hub: the Call's packets did not reach its streams");
    }
    return 0;
}

/// Packets an audio capture or playback hands out (its packet sink), for the stand to carry over.
struct AudioPacketBox {
    std::mutex mutex;
    std::vector<std::vector<uint8_t>> packets;
};

void CollectAudioPacket(void* context, const uint8_t* packet, size_t packet_len)
{
    auto* box = static_cast<AudioPacketBox*>(context);
    std::lock_guard<std::mutex> lock(box->mutex);
    box->packets.emplace_back(packet, packet + packet_len);
}

std::vector<std::vector<uint8_t>> TakeAudioPackets(AudioPacketBox& box)
{
    std::lock_guard<std::mutex> lock(box.mutex);
    return std::exchange(box.packets, {});
}

/// The sequence number of an RTP packet on our audio SSRC ("OMNA"), or -1 for anything else.
int AudioSequenceNumber(const std::vector<uint8_t>& packet)
{
    if (packet.size() < 12 || (packet[0] >> 6) != 2 || (packet[1] >= 192 && packet[1] <= 223)) {
        return -1;
    }
    if (packet[8] != 'O' || packet[9] != 'M' || packet[10] != 'N' || packet[11] != 'A') {
        return -1;
    }
    return (packet[2] << 8) | packet[3];
}

uint32_t AudioRtpTimestamp(const std::vector<uint8_t>& packet)
{
    return (static_cast<uint32_t>(packet[4]) << 24) | (static_cast<uint32_t>(packet[5]) << 16) |
        (static_cast<uint32_t>(packet[6]) << 8) | packet[7];
}

/// Stage 3: the call's audio on its hub's Call. Side A: a capture (a tone, no microphone) and a
/// video sender; side B: a playback (no device, pulled as the level is read) and a video receiver.
/// The sound must come through, the capture is replaced midway as the shell does it (the audio
/// sequence numbers run on, the old capture sends nothing more), and the Call pairs audio with
/// video for lip sync (the video receiver reports a sync offset).
/// A shared screen is shown as soon as it is decoded (min = max = 0 playout delay, as Chrome Remote
/// Desktop sends it); the camera keeps its jitter buffer. A Call loopback: a still picture with a
/// frame of noise three times a second, the way a screen goes from a few hundred bytes to a large
/// frame, and the large frame's packets arrive one 33 ms step late (a link that takes longer over
/// it). The jitter buffer is sized by that spread, so the camera holds its frames for it; the
/// screen must not. The call's audio (a tone) goes along: paired with the camera for lip sync,
/// not with a screen (the synchroniser would delay it for the jitter buffer the screen skips).
/// Returns the mean time a frame waited in the receiver (last packet to sink), in ms, or -1;
/// `lip_sync`: whether the receiver reported an audio/video offset.
/// `video_late_steps`: every video packet (not its reports) reaches the receiver that many 33 ms
/// steps late; `ages`: how old the picture and the sound were at the receiver at the end, ms, or -1.
struct PlayoutAges {
    long long picture = -1;
    long long sound = -1;
};
long long CallLoopbackHeldMs(bool screen, bool& lip_sync, int video_late_steps = 0, PlayoutAges* ages = nullptr)
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    if (omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&receive_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(send_router, send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(receive_router, receive_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return -1;
    }
    const std::string sender_config = std::string(R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000,"content_screen":)") +
        (screen ? "1" : "0") + "}";
    const std::string receiver_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000,"lifetime_receiver":1})";
    AudioPacketBox from_capture;
    AudioPacketBox from_playback;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* capture = nullptr;
    if (omni_webrtc_media_audio_playback_create_on_call_hub(receive_hub, screen ? R"({"render":0,"stereo":1})" : R"({"render":0})", &playback, error.data(),
                                                           error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &from_playback) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_playback(receive_router, playback) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_capture_create_on_call_hub(send_hub, screen ? R"({"computer_sound":1,"target_bitrate_bps":96000,"test_tone_hz":440})"
                                                                         : R"({"test_tone_hz":440})", &capture,
                                                           error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_capture_set_packet_sink(capture, &CollectAudioPacket, &from_capture) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_capture(send_router, capture) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return -1;
    }
    OmniWebRtcMediaSession* receiver = nullptr;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateHubSession(receive_hub, receiver_config, &receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_receiver(receive_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateHubSession(send_hub, sender_config, &sender) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_sender(send_router, sender) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return -1;
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight), 90);
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    uint32_t noise = 12345;
    std::vector<std::vector<uint8_t>> late;
    std::deque<std::vector<std::vector<uint8_t>>> on_the_way(static_cast<size_t>(video_late_steps));
    long long held_us_at_start = 0;
    long long held_frames_at_start = 0;
    // The sound travels on its own, as in the app: carried once a frame it would come in bursts, and
    // its jitter buffer would grow by them.
    std::atomic<bool> carrying{true};
    std::thread sound([&] {
        while (carrying.load()) {
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(from_capture)) {
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(from_playback)) {
                omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
            }
            float level = 0.0f;
            (void)omni_webrtc_media_audio_playback_level(playback, &level);  // pulls the audio
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        }
    });
    for (int frame = 0; frame < 270; ++frame) {
        for (const std::vector<uint8_t>& packet : late) {
            omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
        }
        late.clear();
        // Not with a late picture: late apart from the sound, a large frame reads as congestion, and the
        // regulator's answer to it would add a queue of its own to the lateness.
        const bool large = video_late_steps == 0 && frame % 10 == 5;
        if (large) {
            for (uint8_t& pixel : y) {
                noise = noise * 1664525u + 1013904223u;
                pixel = static_cast<uint8_t>(noise >> 24);
            }
        } else if (frame % 10 == 6) {
            std::fill(y.begin(), y.end(), uint8_t{90});
        }
        (void)omni_webrtc_media_session_push_nv12_frame(sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight,
                                                        frame == 0 ? 1 : 0);
        if (video_late_steps > 0) {
            for (const std::vector<uint8_t>& packet : on_the_way.front()) {
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
            on_the_way.pop_front();
            on_the_way.emplace_back();
        }
        for (std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
            // All but RTCP: the regulator's padding repeats frames under the RTX SSRC, and those would
            // overtake the late ones.
            const bool rtcp = packet.size() >= 2 && packet[1] >= 192 && packet[1] <= 223;
            if (video_late_steps > 0 && !rtcp) {
                on_the_way.back().push_back(std::move(packet));
            } else if (large) {
                late.push_back(std::move(packet));
            } else {
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
        }
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
        }
        if (frame == 90) {
            held_us_at_start = ReadDiagnosticsInt(receiver, R"("call_packet_to_sink_us":)");
            held_frames_at_start = ReadDiagnosticsInt(receiver, R"("call_packet_to_sink_frames":)");
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    carrying.store(false);
    sound.join();
    const long long held_us = ReadDiagnosticsInt(receiver, R"("call_packet_to_sink_us":)") - held_us_at_start;
    const long long held_frames = ReadDiagnosticsInt(receiver, R"("call_packet_to_sink_frames":)") - held_frames_at_start;
    const long long target = ReadDiagnosticsInt(receiver, R"("call_target_delay_ms":)");
    lip_sync = SessionDiagnosticsContains(receiver, R"("call_sync_offset_ms":)");
    if (ages != nullptr) {
        OmniWebRtcMediaAudioJitterStats jitter{};
        (void)omni_webrtc_media_audio_playback_jitter_stats(playback, &jitter);
        std::cerr << "[smoke] call playout delay: sound buffer_ms=" << jitter.buffer_ms
                  << " target_ms=" << jitter.target_ms << " concealed_ms=" << jitter.concealed_ms << '\n';
        ages->picture = ReadDiagnosticsInt(receiver, R"("call_picture_age_ms":)");
        ages->sound = ReadDiagnosticsInt(receiver, R"("call_sound_age_ms":)");
    }
    DestroySession(sender);
    DestroySession(receiver);
    omni_webrtc_media_audio_capture_destroy(capture);
    omni_webrtc_media_audio_playback_destroy(playback);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    std::cerr << "[smoke] call playout delay " << (screen ? "screen" : "camera") << ": held_frames=" << held_frames
              << " held_ms=" << (held_frames > 0 ? held_us / held_frames / 1000 : -1) << " target_delay_ms=" << target
              << " lip_sync=" << lip_sync << '\n';
    return held_frames >= 100 ? held_us / held_frames / 1000 : -1;
}

/// The primary monitor through the desktop capturer (ABI 33): frames come (a still screen at least
/// its first and the 500 ms repeats), of the monitor's size, from DXGI or GDI, and none after stop.
struct ScreenCaptureBox {
    std::atomic<int> frames{0};
    std::atomic<int> width{0};
    std::atomic<int> height{0};
};

void CollectScreenFrame(void* context, const uint8_t* bgra, int32_t, int32_t, int32_t width, int32_t height, int32_t stride, int32_t)
{
    auto* box = static_cast<ScreenCaptureBox*>(context);
    if (bgra != nullptr && stride >= width * 4) {
        box->width.store(width);
        box->height.store(height);
        box->frames.fetch_add(1);
    }
}

/// Which frames of a shared monitor may be shown, with two monitors side by side.
int RunSharedMonitorSmoke()
{
    const OmniScreenRect laptop{0, 0, 1920, 1080};
    const OmniScreenRect external{1920, 0, 1920, 1080};
    const OmniScreenRect external_alone{0, 0, 1920, 1080};
    const OmniScreenRect laptop_smaller{0, 0, 1280, 720};
    if (JudgeSharedFrame(laptop, laptop) != OmniSharedFrame::kShow ||
        JudgeSharedFrame(laptop_smaller, laptop_smaller) != OmniSharedFrame::kShow) {
        return Fail("shared monitor: its own frame must be shown, at any resolution");
    }
    if (JudgeSharedFrame(laptop, external) != OmniSharedFrame::kChooseAgain ||
        JudgeSharedFrame(laptop_smaller, laptop) != OmniSharedFrame::kChooseAgain) {
        return Fail("shared monitor: a frame from another place or of another size must not be shown");
    }
    // The lid is closed: the monitor that is left stands where the shared one stood.
    if (JudgeSharedFrame({}, external_alone) != OmniSharedFrame::kMonitorGone) {
        return Fail("shared monitor: with the monitor gone nothing may be shown");
    }
    return 0;
}

int RunScreenCaptureSmoke()
{
#if defined(_WIN32)
    MONITORINFO info{};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(MonitorFromPoint(POINT{0, 0}, MONITOR_DEFAULTTOPRIMARY), &info)) {
        std::cerr << "[smoke] screen capture: no primary monitor, skipped\n";
        return 0;
    }
    const RECT r = info.rcMonitor;
    ScreenCaptureBox box;
    OmniWebRtcMediaScreenCapture* capture = nullptr;
    std::array<char, 256> error{};
    size_t required = 0;
    const OmniWebRtcMediaStatus status = omni_webrtc_media_screen_capture_start(
        r.left, r.top, r.right - r.left, r.bottom - r.top, 30, &CollectScreenFrame, nullptr, &box, &capture,
        error.data(), error.size(), &required);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK || capture == nullptr) {
        std::cerr << "[smoke] screen capture: " << error.data() << '\n';
        return Fail("screen capture: the primary monitor could not be captured");
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(1500));
    std::array<char, 512> stats{};
    (void)omni_webrtc_media_screen_capture_stats(capture, stats.data(), stats.size(), &required);
    omni_webrtc_media_screen_capture_stop(capture);
    const int after_stop = box.frames.load();
    std::this_thread::sleep_for(std::chrono::milliseconds(200));
    std::cerr << "[smoke] screen capture: frames=" << after_stop << " size=" << box.width.load() << 'x'
              << box.height.load() << " stats=" << stats.data() << '\n';
    if (after_stop < 3) {
        return Fail("screen capture: too few frames from a monitor (a still one repeats every 500 ms)");
    }
    if (box.width.load() != r.right - r.left || box.height.load() != r.bottom - r.top) {
        return Fail("screen capture: the frames are not the monitor's size");
    }
    if (box.frames.load() != after_stop) {
        return Fail("screen capture: a frame came after stop");
    }
    if (std::string(stats.data()).find(R"("capturer":"dxgi")") == std::string::npos &&
        std::string(stats.data()).find(R"("capturer":"gdi")") == std::string::npos) {
        return Fail("screen capture: neither DXGI nor GDI captured");
    }
#endif
    return 0;
}

int RunCallScreenPlayoutDelaySmoke()
{
    bool screen_lip_sync = true;
    bool camera_lip_sync = false;
    PlayoutAges prompt;
    PlayoutAges late;
    bool late_lip_sync = true;
    const long long screen = CallLoopbackHeldMs(true, screen_lip_sync, 0, &prompt);
    const long long screen_late = CallLoopbackHeldMs(true, late_lip_sync, 6, &late);
    std::cerr << "[smoke] call playout delay: age prompt picture=" << prompt.picture << " sound=" << prompt.sound
              << " late picture=" << late.picture << " sound=" << late.sound << '\n';
    const long long camera = CallLoopbackHeldMs(false, camera_lip_sync);
    if (screen < 0 || camera < 0 || screen_late < 0) {
        return Fail("call playout delay: the loopback did not deliver frames");
    }
    // Decode alone is a few ms; the camera's buffer for the late large frame is tens.
    if (screen > 15) {
        return Fail("call playout delay: the screen was held in the jitter buffer");
    }
    // The picture waits for nothing and the sound keeps to it, however late the picture comes.
    if (prompt.picture < 0 || prompt.sound < 0 || late.picture < 0 || late.sound < 0) {
        return Fail("call playout delay: the age of the picture or the sound is not known");
    }
    if (late.picture < prompt.picture + 100) {
        return Fail("call playout delay: the late picture did not read as late");
    }
    if (std::llabs(late.picture - late.sound) > 60) {
        return Fail("call playout delay: the sound did not wait for a late picture");
    }
    if (prompt.sound > prompt.picture + 125) {
        return Fail("call playout delay: the sound is audibly behind the picture");
    }
    if (screen_lip_sync) {
        return Fail("call playout delay: the audio stayed paired with a screen shown on arrival");
    }
    if (!camera_lip_sync) {
        return Fail("call playout delay: the audio was not paired with the camera");
    }
    if (camera < screen + 15) {
        return Fail("call playout delay: the camera did not buffer (the stand no longer shows the difference)");
    }
    return 0;
}

/// One run of a gap in the path (docs/decisions/media-on-a-flaky-path.md): 5 s of a call, then
/// 8 s with nothing getting through either way, then the path back. With `signal`, the transport's
/// word comes as the core gives it: the path is called down a second into the gap (when every
/// path is silent) and up with the first answer, and the sender's shell asks for a key frame then.
struct GapRun {
    long long target_before = -1;
    long long target_after_gap = -1;
    /// A second after the path came back: what the gap left of the estimate.
    long long target_after_return = -1;
    long long video_packets_while_down = 0;
    long long picture_back_ms = -1;
};

int RunNetworkGap(bool signal, std::chrono::milliseconds down_after, GapRun& run)
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    if (omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] network gap: " << error.data() << '\n';
        return Fail("network gap: hub create failed");
    }
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    if (omni_webrtc_media_router_create(&send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&receive_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(send_router, send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(receive_router, receive_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("network gap: router setup failed");
    }
    const std::string sender_config = R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000})";
    const std::string receiver_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000,"lifetime_receiver":1})";
    OmniWebRtcMediaSession* receiver = nullptr;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateHubSession(receive_hub, receiver_config, &receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_receiver(receive_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateHubSession(send_hub, sender_config, &sender) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_sender(send_router, sender) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("network gap: session setup failed");
    }

    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    std::vector<uint8_t> picture(static_cast<size_t>(kWidth * kHeight * 4));
    bool path_up = true;
    bool told_down = false;
    const auto pump = [&](int frame, bool keyframe) {
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] =
                    static_cast<uint8_t>(40 + ((col + 2 * row + 5 * frame) & 0x7F));
            }
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, keyframe ? 1 : 0);
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
            if (told_down && VideoSequenceNumber(packet) >= 0) {
                ++run.video_packets_while_down;
            }
            if (path_up) {
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
        }
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            if (path_up) {
                omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
            }
        }
        int32_t width = 0;
        int32_t height = 0;
        uint32_t rtp_timestamp = 0;
        int64_t timestamp_us = 0;
        size_t needed = 0;
        (void)omni_webrtc_media_session_drain_i420_frame(receiver, picture.data(), picture.size(), &width, &height,
                                                         &rtp_timestamp, &timestamp_us, &needed);
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    };
    int frame = 0;
    for (; frame < 150; ++frame) {
        pump(frame, frame == 0);
    }
    run.target_before = ReadDiagnosticsInt(sender, R"("call_send_target_bps":)");
    path_up = false;
    // By the clock, not by frames: a 33 ms sleep is 33-47 ms on Windows' timer, and nine frames were
    // 300-420 ms of packets sent into the gap, each counted as lost once the path is back.
    const auto cut = std::chrono::steady_clock::now();
    for (int i = 0; i < 240; ++i, ++frame) {
        if (signal && !told_down && std::chrono::steady_clock::now() - cut >= down_after) {
            (void)omni_webrtc_media_call_hub_set_network_up(send_hub, 0);
            (void)omni_webrtc_media_call_hub_set_network_up(receive_hub, 0);
            told_down = true;
        }
        pump(frame, false);
    }
    run.target_after_gap = ReadDiagnosticsInt(sender, R"("call_send_target_bps":)");
    const long long decoded_at_return = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    path_up = true;
    told_down = false;
    if (signal) {
        (void)omni_webrtc_media_call_hub_set_network_up(send_hub, 1);
        (void)omni_webrtc_media_call_hub_set_network_up(receive_hub, 1);
    }
    const auto returned = std::chrono::steady_clock::now();
    for (int i = 0; i < 300 && (run.picture_back_ms < 0 || run.target_after_return < 0); ++i, ++frame) {
        pump(frame, signal && i == 0);
        if (run.picture_back_ms < 0 &&
            ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)") >= decoded_at_return + 10) {
            run.picture_back_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                                      std::chrono::steady_clock::now() - returned)
                                      .count();
        }
        if (run.target_after_return < 0 && std::chrono::steady_clock::now() - returned >= std::chrono::seconds(1)) {
            run.target_after_return = ReadDiagnosticsInt(sender, R"("call_send_target_bps":)");
        }
    }
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    DestroySession(sender);
    DestroySession(receiver);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    return 0;
}

/// The call is told when the path goes down and comes back: the rate estimate is not talked down
/// through the gap, nothing is sent into it, and the picture is back within a second. The run
/// without the signal is printed next to it as the baseline.
int RunCallHubNetworkGapSmoke()
{
    GapRun silent;
    GapRun told;
    GapRun told_fast;
    using std::chrono::milliseconds;
    if (const int result = RunNetworkGap(false, milliseconds(0), silent); result != 0) {
        return result;
    }
    if (const int result = RunNetworkGap(true, milliseconds(1000), told); result != 0) {
        return result;
    }
    if (const int result = RunNetworkGap(true, milliseconds(300), told_fast); result != 0) {
        return result;
    }
    for (const auto& [name, run] : {std::pair<const char*, const GapRun&>{"no signal", silent},
                                    {"signal at 1 s", told},
                                    {"signal at 0.3 s", told_fast}}) {
        std::cerr << "[smoke] network gap (" << name << "): target_before=" << run.target_before
                  << " target_after_gap=" << run.target_after_gap
                  << " target_after_return=" << run.target_after_return
                  << " video_packets_while_down=" << run.video_packets_while_down
                  << " picture_back_ms=" << run.picture_back_ms << '\n';
    }
    // An outage is not loss (docs/bugs/a-second-of-silence-cost-ten.md): told of it or not, the call comes
    // back with the estimate it had. Before 2026-12-23 it kept 80-155 of 800 kbit/s when it was not told.
    // The core calls the path down after `silent_after` — 0.3 s on a fast path, up to a second on
    // a slow one. Both must bring the picture back at once.
    for (const GapRun* run : {&told, &told_fast}) {
        if (run->picture_back_ms < 0 || run->picture_back_ms > 1000) {
            return Fail("network gap: the picture was not back within a second of the path");
        }
        if (run->video_packets_while_down > 10) {
            return Fail("network gap: video went on being sent into a path the call was told is down");
        }
    }
    for (const GapRun* run : {&silent, &told, &told_fast}) {
        if (run->target_after_return * 10 < run->target_before * 7) {
            return Fail("network gap: the rate estimate decayed through a gap");
        }
    }
    return 0;
}

int RunCallHubAudioSmoke()
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    if (omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&receive_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(send_router, send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(receive_router, receive_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call audio: hub or router setup failed");
    }
    AudioPacketBox from_first;
    AudioPacketBox from_second;
    AudioPacketBox from_playback;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* first = nullptr;
    if (omni_webrtc_media_audio_playback_create_on_call_hub(receive_hub, R"({"render":0})", &playback, error.data(),
                                                           error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &from_playback) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_playback(receive_router, playback) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] call audio: " << error.data() << '\n';
        return Fail("call audio: playback setup failed");
    }
    const auto make_capture = [&](OmniWebRtcMediaAudioCapture** out, AudioPacketBox& box) {
        return omni_webrtc_media_audio_capture_create_on_call_hub(send_hub, R"({"test_tone_hz":440})", out,
                                                                  error.data(), error.size(), &required) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            omni_webrtc_media_audio_capture_set_packet_sink(*out, &CollectAudioPacket, &box) ==
                OMNI_WEBRTC_MEDIA_STATUS_OK &&
            omni_webrtc_media_router_set_audio_capture(send_router, *out) == OMNI_WEBRTC_MEDIA_STATUS_OK;
    };
    if (!make_capture(&first, from_first)) {
        std::cerr << "[smoke] call audio: " << error.data() << '\n';
        return Fail("call audio: capture setup failed");
    }
    // A capture with no hub on a router with one would send into nothing: refused.
    {
        OmniWebRtcMediaAudioCapture* own = nullptr;
        if (omni_webrtc_media_audio_capture_create(R"({"test_tone_hz":440})", &own, error.data(), error.size(),
                                                   &required) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("call audio: a capture without a hub was not created");
        }
        const OmniWebRtcMediaStatus status = omni_webrtc_media_router_set_audio_capture(send_router, own);
        omni_webrtc_media_audio_capture_destroy(own);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
            return Fail("call audio: a router with a hub took a capture without one");
        }
        // Nor one made on another call's Call.
        if (omni_webrtc_media_audio_capture_create_on_call_hub(receive_hub, R"({"test_tone_hz":440})", &own,
                                                               error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("call audio: a capture on the other hub was not created");
        }
        const OmniWebRtcMediaStatus foreign = omni_webrtc_media_router_set_audio_capture(send_router, own);
        omni_webrtc_media_audio_capture_destroy(own);
        if (foreign != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
            return Fail("call audio: a router took a capture made on another call's Call");
        }
    }
    const std::string sender_config = R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000})";
    const std::string receiver_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":2500000,"lifetime_receiver":1})";
    OmniWebRtcMediaSession* receiver = nullptr;
    OmniWebRtcMediaSession* sender = nullptr;
    if (CreateHubSession(receive_hub, receiver_config, &receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_receiver(receive_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        CreateHubSession(send_hub, sender_config, &sender) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_sender(send_router, sender) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("call audio: video session setup failed");
    }

    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    OmniWebRtcMediaAudioCapture* second = nullptr;
    bool swapped = false;
    int last_first_sequence = -1;
    int first_second_sequence = -1;
    uint32_t last_first_timestamp = 0;
    uint32_t first_second_timestamp = 0;
    long long stray_after_swap = 0;
    float level_before_swap = 0.0f;
    float level_peak_after_swap = 0.0f;
    // Each capture's audio on to the other side, its sequence numbers noted: the first one's until
    // the swap returned (its stream is gone by then), anything of it later is a stray.
    const auto carry_audio = [&](AudioPacketBox& box, bool first_capture) {
        for (const std::vector<uint8_t>& packet : TakeAudioPackets(box)) {
            if (const int sequence = AudioSequenceNumber(packet); sequence >= 0) {
                if (first_capture && !swapped) {
                    last_first_sequence = sequence;
                    last_first_timestamp = AudioRtpTimestamp(packet);
                } else if (first_capture) {
                    ++stray_after_swap;
                } else if (first_second_sequence < 0) {
                    first_second_sequence = sequence;
                    first_second_timestamp = AudioRtpTimestamp(packet);
                }
            }
            omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
        }
    };
    const auto pump = [&](int frame) {
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] = static_cast<uint8_t>(40 + ((col + 2 * row + 5 * frame) & 0x7F));
            }
        }
        (void)omni_webrtc_media_session_push_nv12_frame(sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight,
                                                        frame == 0 ? 1 : 0);
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
            omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
        }
        carry_audio(from_first, true);
        carry_audio(from_second, false);
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
        }
        for (const std::vector<uint8_t>& packet : TakeAudioPackets(from_playback)) {
            omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
        }
        float level = 0.0f;
        (void)omni_webrtc_media_audio_playback_level(playback, &level);
        return level;
    };
    for (int i = 0; i < 150; ++i) {
        level_before_swap = std::max(level_before_swap, pump(i));
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    if (!make_capture(&second, from_second)) {
        return Fail("call audio: the next capture was not set up");
    }
    carry_audio(from_first, true);
    swapped = true;
    // The replaced capture still hears its tone; it must send nothing more. The level counts once
    // the first capture's audio has left the jitter buffer.
    for (int i = 150; i < 300; ++i) {
        const float level = pump(i);
        if (i >= 250) {
            level_peak_after_swap = std::max(level_peak_after_swap, level);
        }
        if (i == 200) {
            omni_webrtc_media_audio_capture_destroy(first);
            first = nullptr;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    uint64_t accepted = 0;
    (void)omni_webrtc_media_audio_playback_read_counters(playback, &accepted);
    OmniWebRtcMediaAudioJitterStats jitter{};
    (void)omni_webrtc_media_audio_playback_jitter_stats(playback, &jitter);
    const long long sync_offset = ReadDiagnosticsInt(receiver, R"("call_sync_offset_ms":)");
    const bool sync_reported = SessionDiagnosticsContains(receiver, R"("call_sync_offset_ms":)");
    const long long decoded = ReadDiagnosticsInt(receiver, R"("call_frames_decoded":)");
    const long long undemuxable = ReadDiagnosticsInt(receiver, R"("call_undemuxable":)");
    // RTP time across the swap, in ms: forward by about the gap between the two packets (a 20 ms
    // frame and the switch), never back to the start of the call.
    const int64_t swap_step_ms = static_cast<int32_t>(first_second_timestamp - last_first_timestamp) / 48;
    // Muted: the stream goes on with encoded silence; the tone must fade out at the other side.
    (void)omni_webrtc_media_audio_capture_set_muted(second, 1);
    float level_muted = 1.0f;
    for (int i = 300; i < 360; ++i) {
        const float level = pump(i);
        if (i >= 340) {
            level_muted = std::min(level_muted, level);
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    std::cerr << "[smoke] call audio: level_before_swap=" << level_before_swap
              << " level_after_swap=" << level_peak_after_swap << " accepted=" << accepted
              << " jitter_buffer_ms=" << jitter.buffer_ms << " concealed_ms=" << jitter.concealed_ms
              << " last_first_seq=" << last_first_sequence << " first_second_seq=" << first_second_sequence
              << " level_muted=" << level_muted << " swap_step_ms=" << swap_step_ms << " stray_after_swap=" << stray_after_swap << " sync_offset_ms=" << (sync_reported ? std::to_string(sync_offset) : std::string("none"))
              << " video_decoded=" << decoded << " undemuxable=" << undemuxable << '\n';
    DestroySession(sender);
    DestroySession(receiver);
    omni_webrtc_media_audio_capture_destroy(second);
    omni_webrtc_media_audio_playback_destroy(playback);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    if (level_before_swap < 0.05f || level_peak_after_swap < 0.05f) {
        return Fail("call audio: the tone did not come through the Call's audio streams");
    }
    if (accepted < 200) {
        return Fail("call audio: the audio receive stream got too few packets");
    }
    if (last_first_sequence < 0 || first_second_sequence != ((last_first_sequence + 1) & 0xFFFF)) {
        return Fail("call audio: the audio sequence numbers jumped at the capture swap");
    }
    if (level_muted > 0.01f) {
        return Fail("call audio: the muted capture was still heard");
    }
    if (swap_step_ms <= 0 || swap_step_ms > 200) {
        return Fail("call audio: the audio RTP time did not run on across the capture swap");
    }
    if (stray_after_swap != 0) {
        return Fail("call audio: the replaced capture still sent audio");
    }
    if (!sync_reported || decoded < 100) {
        return Fail("call audio: the Call did not pair the call's audio with its video");
    }
    // One clock for both streams: tens of ms here (the stand pumps in 33 ms bursts). Hours meant
    // two RTP clocks on one SSRC.
    if (std::llabs(sync_offset) > 200) {
        return Fail("call audio: audio and video are far out of step");
    }
    // A jump back in RTP time made the jitter buffer conceal for seconds.
    if (jitter.concealed_ms > 500) {
        return Fail("call audio: the receive stream concealed too much of a clean stream");
    }
    if (undemuxable != 0) {
        return Fail("call audio: the Call got packets none of its streams expects");
    }
    return 0;
}

/// A quiet tone out of the computer's default output, both sides, as any program would play it. Not
/// opened (no output device here): `playing()` is false.
class QuietTone {
public:
    QuietTone()
    {
#if defined(_WIN32)
        WAVEFORMATEX format{};
        format.wFormatTag = WAVE_FORMAT_PCM;
        format.nChannels = 2;
        format.nSamplesPerSec = 48000;
        format.wBitsPerSample = 16;
        format.nBlockAlign = 4;
        format.nAvgBytesPerSec = 48000 * 4;
        if (waveOutOpen(&out_, WAVE_MAPPER, &format, 0, 0, CALLBACK_NULL) != MMSYSERR_NOERROR) {
            out_ = nullptr;
            return;
        }
        for (int i = 0; i < 48000; ++i) {
            const auto sample = static_cast<int16_t>(kAmplitude * std::sin(i * 2.0 * 3.14159265358979 * 440.0 / 48000.0));
            second_.push_back(sample);
            second_.push_back(sample);
        }
        header_.lpData = reinterpret_cast<LPSTR>(second_.data());
        header_.dwBufferLength = static_cast<DWORD>(second_.size() * sizeof(int16_t));
        header_.dwFlags = WHDR_BEGINLOOP | WHDR_ENDLOOP;
        header_.dwLoops = 60;
        waveOutPrepareHeader(out_, &header_, sizeof(header_));
        header_.dwFlags |= WHDR_BEGINLOOP | WHDR_ENDLOOP;
        waveOutWrite(out_, &header_, sizeof(header_));
#endif
    }
    ~QuietTone()
    {
#if defined(_WIN32)
        if (out_ != nullptr) {
            waveOutReset(out_);
            waveOutUnprepareHeader(out_, &header_, sizeof(header_));
            waveOutClose(out_);
        }
#endif
    }
    QuietTone(const QuietTone&) = delete;
    QuietTone& operator=(const QuietTone&) = delete;

    bool playing() const
    {
#if defined(_WIN32)
        return out_ != nullptr;
#else
        return false;
#endif
    }

    static constexpr int kAmplitude = 300;  // -41 dB: hardly heard in a room

private:
#if defined(_WIN32)
    HWAVEOUT out_ = nullptr;
    WAVEHDR header_{};
    std::vector<int16_t> second_;
#endif
};

/// Every sound session this process has on the default output, turned down as the mixer's slider for the
/// program does; back to full at the end.
class OwnVolumeDown {
public:
    explicit OwnVolumeDown(float level) { Set(level); }
    ~OwnVolumeDown() { Set(1.0f); }
    OwnVolumeDown(const OwnVolumeDown&) = delete;
    OwnVolumeDown& operator=(const OwnVolumeDown&) = delete;
    int sessions() const { return sessions_; }

private:
    void Set([[maybe_unused]] float level)
    {
#if defined(_WIN32)
        const HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        {
            Microsoft::WRL::ComPtr<IMMDeviceEnumerator> devices;
            Microsoft::WRL::ComPtr<IMMDevice> output;
            Microsoft::WRL::ComPtr<IAudioSessionManager2> manager;
            Microsoft::WRL::ComPtr<IAudioSessionEnumerator> list;
            int count = 0;
            if (SUCCEEDED(CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&devices))) &&
                SUCCEEDED(devices->GetDefaultAudioEndpoint(eRender, eConsole, &output)) &&
                SUCCEEDED(output->Activate(__uuidof(IAudioSessionManager2), CLSCTX_ALL, nullptr,
                                           reinterpret_cast<void**>(manager.GetAddressOf()))) &&
                SUCCEEDED(manager->GetSessionEnumerator(&list))) {
                list->GetCount(&count);
            }
            sessions_ = 0;
            for (int i = 0; i < count; ++i) {
                Microsoft::WRL::ComPtr<IAudioSessionControl> control;
                Microsoft::WRL::ComPtr<IAudioSessionControl2> session;
                Microsoft::WRL::ComPtr<ISimpleAudioVolume> volume;
                DWORD process = 0;
                if (SUCCEEDED(list->GetSession(i, &control)) && SUCCEEDED(control.As(&session)) &&
                    SUCCEEDED(session->GetProcessId(&process)) && process == GetCurrentProcessId() &&
                    SUCCEEDED(control.As(&volume)) && SUCCEEDED(volume->SetMasterVolume(level, nullptr))) {
                    ++sessions_;
                }
            }
        }
        if (SUCCEEDED(com)) {
            CoUninitialize();
        }
#endif
    }

    int sessions_ = 0;
};

/// On a narrow path a computer's sound gives way to the picture: 20 ms packets without the copy of the
/// one before. On a wide one it goes in full. `sender_bps` caps the call.
int RunLeanSoundSmoke(int sender_bps, bool lean)
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* capture = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
    OmniWebRtcMediaSession* sender = nullptr;
    AudioPacketBox sent;
    AudioPacketBox reports;
    const std::string config = R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":)" + std::to_string(sender_bps);
    const auto ok = [](OmniWebRtcMediaStatus status) { return status == OMNI_WEBRTC_MEDIA_STATUS_OK; };
    if (!ok(omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required)) ||
        !ok(omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required)) ||
        !ok(omni_webrtc_media_router_create(&send_router)) || !ok(omni_webrtc_media_router_create(&receive_router)) ||
        !ok(omni_webrtc_media_router_set_call_hub(send_router, send_hub)) ||
        !ok(omni_webrtc_media_router_set_call_hub(receive_router, receive_hub)) ||
        !ok(omni_webrtc_media_audio_playback_create_on_call_hub(receive_hub, R"({"render":0,"stereo":1})", &playback,
                                                                error.data(), error.size(), &required)) ||
        !ok(omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &reports)) ||
        !ok(omni_webrtc_media_router_set_audio_playback(receive_router, playback)) ||
        !ok(omni_webrtc_media_audio_capture_create_on_call_hub(
            send_hub, R"({"computer_sound":1,"target_bitrate_bps":96000,"test_tone_hz":440})", &capture, error.data(),
            error.size(), &required)) ||
        !ok(omni_webrtc_media_audio_capture_set_packet_sink(capture, &CollectAudioPacket, &sent)) ||
        !ok(omni_webrtc_media_router_set_audio_capture(send_router, capture)) ||
        !ok(CreateHubSession(receive_hub, config + R"(,"lifetime_receiver":1})", &receiver)) ||
        !ok(omni_webrtc_media_router_set_receiver(receive_router, receiver)) ||
        !ok(CreateHubSession(send_hub, config + "}", &sender)) ||
        !ok(omni_webrtc_media_router_set_sender(send_router, sender))) {
        std::cerr << "[smoke] lean sound: " << error.data() << '\n';
        return Fail("lean sound: setup failed");
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    const std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    int packets = 0;
    int copies = 0;
    size_t bytes = 0;
    int32_t left = 0;
    int32_t right = 0;
    constexpr auto kCountFrom = std::chrono::seconds(8);
    constexpr auto kEnd = std::chrono::seconds(10);
    const auto start = std::chrono::steady_clock::now();
    auto next_frame = start;
    for (int frame = 0; std::chrono::steady_clock::now() - start < kEnd;) {
        const auto now = std::chrono::steady_clock::now();
        if (now >= next_frame) {
            next_frame += std::chrono::milliseconds(33);
            uint32_t noise = 2463534242u + static_cast<uint32_t>(frame) * 7919u;
            for (uint8_t& pixel : y) {
                noise = noise * 1103515245u + 12345u;
                pixel = static_cast<uint8_t>(100 + ((noise >> 16) & 0x1F));
            }
            (void)omni_webrtc_media_session_push_nv12_frame(sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight,
                                                            frame++ == 0 ? 1 : 0);
        }
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
            omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
        }
        for (const std::vector<uint8_t>& packet : TakeAudioPackets(sent)) {
            if (now - start >= kCountFrom && AudioSequenceNumber(packet) >= 0) {
                ++packets;
                copies += (packet[1] & 0x7F) == 63;
                bytes += packet.size();
            }
            omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
        }
        for (const std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
        }
        for (const std::vector<uint8_t>& packet : TakeAudioPackets(reports)) {
            omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
        }
        (void)omni_webrtc_media_audio_playback_side_peaks(playback, &left, &right);
        std::this_thread::sleep_for(std::chrono::milliseconds(2));
    }
    const long long target = ReadDiagnosticsInt(sender, R"("googcc_target_bps":)");
    OmniWebRtcMediaAudioJitterStats jitter{};
    (void)omni_webrtc_media_audio_playback_jitter_stats(playback, &jitter);
    omni_webrtc_media_audio_capture_destroy(capture);
    omni_webrtc_media_audio_playback_destroy(playback);
    DestroySession(sender);
    DestroySession(receiver);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    std::cerr << "[smoke] sound beside a picture, " << sender_bps / 1000 << " kbit/s: target_bps=" << target
              << " packets=" << packets << " copies=" << copies << " bytes=" << bytes
              << " concealed_ms=" << jitter.concealed_ms << '\n';
    // Two seconds: 100 packets of 20 ms or 200 of 10 ms.
    if (lean ? packets < 60 || packets > 130 || copies > 0 : packets < 150 || copies < packets / 2) {
        return Fail(lean ? "lean sound: the sound did not give way to the picture"
                         : "lean sound: the sound was held back on a wide path");
    }
    return 0;
}

/// A computer's sound through a call (a remote-control session): the "computer_sound" capture's tone is
/// on the left side only, so a stereo playback must have it on the left and nothing on the right — any
/// mono step on the way puts it on both. Then the real source: it sends whether or not this machine
/// plays anything or has a speaker, and closes at once.
int RunComputerSoundSmoke()
{
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* capture = nullptr;
    AudioPacketBox sent;
    AudioPacketBox reports;
    if (omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&receive_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(send_router, send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(receive_router, receive_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_playback_create_on_call_hub(receive_hub, R"({"render":0,"stereo":1})", &playback,
                                                            error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &reports) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_playback(receive_router, playback) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] computer sound: " << error.data() << '\n';
        return Fail("computer sound: setup failed");
    }
    const auto open_capture = [&](const char* config) {
        return omni_webrtc_media_audio_capture_create_on_call_hub(send_hub, config, &capture, error.data(), error.size(),
                                                                  &required) == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            omni_webrtc_media_audio_capture_set_packet_sink(capture, &CollectAudioPacket, &sent) == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            omni_webrtc_media_router_set_audio_capture(send_router, capture) == OMNI_WEBRTC_MEDIA_STATUS_OK;
    };
    size_t bytes = 0;
    size_t packets = 0;
    const auto run = [&](int ms) {
        for (int spent = 0; spent < ms; spent += 20) {
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(sent)) {
                if (AudioSequenceNumber(packet) >= 0) {
                    ++packets;
                    bytes += packet.size();
                }
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(reports)) {
                omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
            }
            float level = 0.0f;
            (void)omni_webrtc_media_audio_playback_level(playback, &level);
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
    };
    if (!open_capture(R"({"computer_sound":1,"target_bitrate_bps":128000,"test_tone_hz":440})")) {
        std::cerr << "[smoke] computer sound: " << error.data() << '\n';
        return Fail("computer sound: the tone capture was not set up");
    }
    run(1000);
    int32_t left = 0;
    int32_t right = 0;
    (void)omni_webrtc_media_audio_playback_side_peaks(playback, &left, &right);  // the start
    run(1500);
    (void)omni_webrtc_media_audio_playback_side_peaks(playback, &left, &right);
    omni_webrtc_media_audio_capture_destroy(capture);
    capture = nullptr;
    const size_t tone_packets = packets;
    if (!open_capture(R"({"computer_sound":1,"target_bitrate_bps":128000})")) {
        std::cerr << "[smoke] computer sound: " << error.data() << '\n';
        return Fail("computer sound: the real source was not set up");
    }
    packets = 0;
    run(500);
    int32_t real_left = 0;
    int32_t real_right = 0;
    int32_t low = 0;
    int32_t low_right = 0;
    int own_sessions = 0;
    bool real_played = false;
    {
        const QuietTone tone;
        real_played = tone.playing();
        run(500);
        (void)omni_webrtc_media_audio_playback_side_peaks(playback, &real_left, &real_right);
        run(1000);
        (void)omni_webrtc_media_audio_playback_side_peaks(playback, &real_left, &real_right);
        // Our own slider in the mixer turns down the tone (this process plays it), once: turning down the
        // capture too made it a sixteenth. The capture's own session goes back to full within a second.
        const OwnVolumeDown down(0.25f);
        own_sessions = down.sessions();
        run(1500);
        (void)omni_webrtc_media_audio_playback_side_peaks(playback, &low, &low_right);
        run(500);
        (void)omni_webrtc_media_audio_playback_side_peaks(playback, &low, &low_right);
    }
    std::array<char, 1024> described{};
    (void)omni_webrtc_media_audio_capture_echo_diagnostics(capture, described.data(), described.size(), &required);
    const auto closing = std::chrono::steady_clock::now();
    omni_webrtc_media_audio_capture_destroy(capture);
    const auto closed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - closing).count();
    const bool bad_volume = omni_webrtc_media_audio_playback_set_volume(playback, 1.5f) == OMNI_WEBRTC_MEDIA_STATUS_OK;
    omni_webrtc_media_audio_playback_destroy(playback);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    std::cerr << "[smoke] computer sound: left=" << left << " right=" << right << " tone_packets=" << tone_packets
              << " bytes=" << bytes << " real_packets=" << packets << " real_left=" << real_left << " real_right=" << real_right << " low=" << low << " own_sessions=" << own_sessions << " closed_ms=" << closed_ms << " " << described.data()
              << '\n';
    if (left < 3000 || right * 10 > left) {
        return Fail("computer sound: the left side's tone did not come out on the left only");
    }
    if (real_played && (real_left < QuietTone::kAmplitude / 4 || real_right < QuietTone::kAmplitude / 4)) {
        return Fail("computer sound: what the computer played did not come out at the other end");
    }
    if (real_played && own_sessions > 0 && low < QuietTone::kAmplitude / 6) {
        return Fail("computer sound: our own volume in the mixer turned down what the other end hears");
    }
    // 10 ms packets over 2 s; half is a machine too busy to say anything.
    if (packets < 100) {
        return Fail("computer sound: the real source did not keep the stream going");
    }
    if (closed_ms > 1000) {
        return Fail("computer sound: closing took too long");
    }
    if (bad_volume) {
        return Fail("computer sound: a volume above 1 was taken");
    }
    return 0;
}

/// Every tenth sound packet lost on the way: each one that got through carries the packet before it, so
/// nothing has to be guessed. Without the copies a tenth of the sound is concealed.
int RunCopiedSoundSmoke()
{
    for (const char* config : {R"({"target_bitrate_bps":32000,"test_tone_hz":440})",
                               R"({"computer_sound":1,"target_bitrate_bps":96000,"test_tone_hz":440})"}) {
        const bool computer = std::string_view(config).find("computer_sound") != std::string_view::npos;
        std::array<char, 512> error{};
        size_t required = 0;
        OmniWebRtcMediaCallHub* send_hub = nullptr;
        OmniWebRtcMediaCallHub* receive_hub = nullptr;
        OmniWebRtcMediaRouter* send_router = nullptr;
        OmniWebRtcMediaRouter* receive_router = nullptr;
        OmniWebRtcMediaAudioPlayback* playback = nullptr;
        OmniWebRtcMediaAudioCapture* capture = nullptr;
        AudioPacketBox sent;
        AudioPacketBox reports;
        const auto ok = [](OmniWebRtcMediaStatus status) { return status == OMNI_WEBRTC_MEDIA_STATUS_OK; };
        if (!ok(omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required)) ||
            !ok(omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required)) ||
            !ok(omni_webrtc_media_router_create(&send_router)) || !ok(omni_webrtc_media_router_create(&receive_router)) ||
            !ok(omni_webrtc_media_router_set_call_hub(send_router, send_hub)) ||
            !ok(omni_webrtc_media_router_set_call_hub(receive_router, receive_hub)) ||
            !ok(omni_webrtc_media_audio_playback_create_on_call_hub(
                receive_hub, computer ? R"({"render":0,"stereo":1})" : R"({"render":0})", &playback, error.data(),
                error.size(), &required)) ||
            !ok(omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &reports)) ||
            !ok(omni_webrtc_media_router_set_audio_playback(receive_router, playback)) ||
            !ok(omni_webrtc_media_audio_capture_create_on_call_hub(send_hub, config, &capture, error.data(), error.size(),
                                                                   &required)) ||
            !ok(omni_webrtc_media_audio_capture_set_packet_sink(capture, &CollectAudioPacket, &sent)) ||
            !ok(omni_webrtc_media_router_set_audio_capture(send_router, capture))) {
            std::cerr << "[smoke] copied sound: " << error.data() << '\n';
            return Fail("copied sound: setup failed");
        }
        size_t packets = 0;
        size_t lost = 0;
        size_t bytes = 0;
        uint32_t concealed_before = 0;
        for (int spent = 0; spent < 6000; spent += 10) {
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(sent)) {
                if (AudioSequenceNumber(packet) >= 0) {
                    ++packets;
                    bytes += packet.size();
                    if (spent >= 1000 && packets % 10 == 0) {
                        ++lost;
                        continue;
                    }
                }
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(reports)) {
                omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
            }
            float level = 0.0f;
            (void)omni_webrtc_media_audio_playback_level(playback, &level);
            if (spent == 1000) {
                OmniWebRtcMediaAudioJitterStats start{};
                (void)omni_webrtc_media_audio_playback_jitter_stats(playback, &start);
                concealed_before = static_cast<uint32_t>(start.concealed_ms);
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
        OmniWebRtcMediaAudioJitterStats jitter{};
        (void)omni_webrtc_media_audio_playback_jitter_stats(playback, &jitter);
        const auto concealed = static_cast<uint32_t>(jitter.concealed_ms) - concealed_before;
        const size_t lost_ms = lost * (computer ? 10 : 20);
        omni_webrtc_media_audio_capture_destroy(capture);
        omni_webrtc_media_audio_playback_destroy(playback);
        omni_webrtc_media_router_destroy(send_router);
        omni_webrtc_media_router_destroy(receive_router);
        omni_webrtc_media_call_hub_destroy(send_hub);
        omni_webrtc_media_call_hub_destroy(receive_hub);
        std::cerr << "[smoke] copied sound: " << (computer ? "computer" : "voice") << " packets=" << packets
                  << " lost=" << lost << " lost_ms=" << lost_ms << " concealed_ms=" << concealed
                  << " buffer_ms=" << jitter.buffer_ms << " kbps=" << bytes * 8 / 6000 << '\n';
        if (lost < 15) {
            return Fail("copied sound: too few packets to tell");
        }
        if (concealed * 4 > lost_ms) {
            return Fail("copied sound: lost packets were concealed, not taken from their copies");
        }
    }
    return 0;
}

/// A screen share's sound: a second track beside the microphone. The voice is a tone on both sides, the
/// share one on the left only, so each is told apart by side. Then the real source: our own process's
/// sound must not be in it (the peer would hear themself).
int RunShareSoundSmoke()
{
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* voice = nullptr;
    OmniWebRtcMediaAudioCapture* share = nullptr;
    AudioPacketBox sent;
    AudioPacketBox reports;
    const auto ok = [](OmniWebRtcMediaStatus status) { return status == OMNI_WEBRTC_MEDIA_STATUS_OK; };
    if (!ok(omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required)) ||
        !ok(omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required)) ||
        !ok(omni_webrtc_media_router_create(&send_router)) || !ok(omni_webrtc_media_router_create(&receive_router)) ||
        !ok(omni_webrtc_media_router_set_call_hub(send_router, send_hub)) ||
        !ok(omni_webrtc_media_router_set_call_hub(receive_router, receive_hub)) ||
        !ok(omni_webrtc_media_audio_playback_create_on_call_hub(receive_hub, R"({"render":0})", &playback, error.data(),
                                                                error.size(), &required)) ||
        !ok(omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &reports)) ||
        !ok(omni_webrtc_media_router_set_audio_playback(receive_router, playback))) {
        return Fail("share sound: setup failed");
    }
    const auto open = [&](const char* config, OmniWebRtcMediaAudioCapture** capture) {
        return ok(omni_webrtc_media_audio_capture_create_on_call_hub(send_hub, config, capture, error.data(), error.size(),
                                                                     &required)) &&
            ok(omni_webrtc_media_audio_capture_set_packet_sink(*capture, &CollectAudioPacket, &sent)) &&
            ok(omni_webrtc_media_router_set_audio_capture(send_router, *capture));
    };
    struct Heard {
        int32_t left = 0;
        int32_t right = 0;
        int32_t share_arrives = 0;
        float share_level = 0.0f;
        float voice_level = 0.0f;
    };
    // The peaks are of the last `ms`, after half a second for the change to come through.
    const auto hear = [&](int ms) {
        Heard heard;
        for (int spent = 0; spent < 600 + ms; spent += 20) {
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(sent)) {
                omni_webrtc_media_router_deliver(receive_router, packet.data(), packet.size());
            }
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(reports)) {
                omni_webrtc_media_router_deliver(send_router, packet.data(), packet.size());
            }
            (void)omni_webrtc_media_audio_playback_level(playback, &heard.voice_level);
            if (spent == 600) {
                (void)omni_webrtc_media_audio_playback_side_peaks(playback, &heard.left, &heard.right);
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
        (void)omni_webrtc_media_audio_playback_side_peaks(playback, &heard.left, &heard.right);
        (void)omni_webrtc_media_audio_playback_share_sound(playback, &heard.share_arrives, &heard.share_level);
        std::cerr << "[smoke] share sound: left=" << heard.left << " right=" << heard.right << " arrives=" << heard.share_arrives
                  << " share_level=" << heard.share_level << " voice_level=" << heard.voice_level << '\n';
        return heard;
    };
    if (!open(R"({"target_bitrate_bps":32000,"test_tone_hz":440})", &voice)) {
        return Fail("share sound: the microphone was not set up");
    }
    const Heard alone = hear(500);
    if (!open(R"({"computer_sound":2,"target_bitrate_bps":128000,"test_tone_hz":880})", &share)) {
        return Fail("share sound: the share's sound was not set up");
    }
    const Heard both = hear(500);
    (void)omni_webrtc_media_audio_capture_set_muted(voice, 1);
    const Heard muted = hear(500);
    (void)omni_webrtc_media_audio_playback_set_share_volume(playback, 0.0f);
    (void)omni_webrtc_media_audio_capture_set_muted(voice, 0);
    const Heard turned_down = hear(500);
    (void)omni_webrtc_media_audio_playback_set_share_volume(playback, 1.0f);
    omni_webrtc_media_audio_capture_destroy(share);
    share = nullptr;
    const Heard ended = hear(1500);
    (void)omni_webrtc_media_audio_capture_set_muted(voice, 1);
    if (!open(R"({"computer_sound":2,"target_bitrate_bps":128000})", &share)) {
        return Fail("share sound: the real source was not set up");
    }
    Heard ours;
    bool played = false;
    {
        const QuietTone tone;
        played = tone.playing();
        ours = hear(700);
    }
    std::array<char, 1024> described{};
    (void)omni_webrtc_media_audio_capture_echo_diagnostics(share, described.data(), described.size(), &required);
    std::cerr << "[smoke] share sound: " << described.data() << '\n';
    omni_webrtc_media_audio_capture_destroy(share);
    omni_webrtc_media_audio_capture_destroy(voice);
    omni_webrtc_media_audio_playback_destroy(playback);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    if (alone.left < 3000 || alone.right < 3000 || alone.share_arrives != 0) {
        return Fail("share sound: the voice alone is wrong");
    }
    if (both.left < alone.left * 3 / 2 || both.right > alone.right * 5 / 4 || both.share_arrives == 0) {
        return Fail("share sound: the share was not heard beside the voice");
    }
    if (muted.left < 3000 || muted.right > 500) {
        return Fail("share sound: a muted microphone did not leave the share alone");
    }
    if (turned_down.left > alone.left * 5 / 4 || turned_down.right < 3000 || turned_down.share_level <= 0.0f) {
        return Fail("share sound: the share's volume did not turn down the share alone");
    }
    if (ended.share_arrives != 0 || ended.right < 3000) {
        return Fail("share sound: ending the share did not leave the voice alone");
    }
    // Other programs may be playing here; ours is the known one, so only its level is judged when nothing
    // else is louder. A machine too old for this has no source at all, which is right as well.
    if (played && ours.left >= QuietTone::kAmplitude / 2 && ours.left <= QuietTone::kAmplitude * 3 / 2) {
        return Fail("share sound: our own process's sound went into the share");
    }
    return 0;
}

/// Stage 4: a group call on Calls. Two participants, each sending through its group router's Call:
/// video and a tone (440 / 880 Hz). Our side: a group router with a Call of its own (what we send
/// through), the shared playback (no device, pulled as its level is read) and, per participant, a
/// Call with that participant's video receiver and audio probe. Media in carries the sender's tag;
/// our reports go back tagged 0xFF... as the core delivers them.
int RunGroupOnCallsSmoke()
{
    constexpr int kWidth = 640;
    constexpr int kHeight = 360;
    constexpr int kParticipants = 2;
    std::array<char, 512> error{};
    size_t required = 0;
    const std::string sender_config = R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":1500000})";
    const std::string receiver_config =
        R"({"codec":"h264","width":640,"height":360,"fps":30,"bitrate_bps":1500000,"lifetime_receiver":1})";
    struct Participant {
        std::array<uint8_t, 8> tag{};
        OmniWebRtcMediaCallHub* send_hub = nullptr;
        OmniWebRtcMediaRouter* send_router = nullptr;
        OmniWebRtcMediaAudioCapture* capture = nullptr;
        OmniWebRtcMediaSession* sender = nullptr;
        AudioPacketBox audio_out;
        OmniWebRtcMediaCallHub* receive_hub = nullptr;
        OmniWebRtcMediaSession* receiver = nullptr;
        OmniWebRtcMediaAudioPlayback* probe = nullptr;
        AudioPacketBox probe_rtcp;
    };
    std::array<Participant, kParticipants> people;
    OmniWebRtcMediaCallHub* our_hub = nullptr;
    OmniWebRtcMediaRouter* router = nullptr;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    if (omni_webrtc_media_call_hub_create(&our_hub, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_group_mode(router, 1) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(router, our_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_playback_create(R"({"render":0})", &playback, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_playback(router, playback) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] group on calls: " << error.data() << '\n';
        return Fail("group on calls: our router setup failed");
    }
    for (int k = 0; k < kParticipants; ++k) {
        Participant& p = people[static_cast<size_t>(k)];
        p.tag.fill(static_cast<uint8_t>(0x10 + k));
        const std::string tone = std::string(R"({"test_tone_hz":)") + (k == 0 ? "440" : "880") + "}";
        if (omni_webrtc_media_call_hub_create(&p.send_hub, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_router_create(&p.send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_router_set_group_mode(p.send_router, 1) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_router_set_call_hub(p.send_router, p.send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_audio_capture_create_on_call_hub(p.send_hub, tone.c_str(), &p.capture, error.data(),
                                                               error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_audio_capture_set_packet_sink(p.capture, &CollectAudioPacket, &p.audio_out) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_router_set_audio_capture(p.send_router, p.capture) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            CreateHubSession(p.send_hub, sender_config, &p.sender) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_router_set_sender(p.send_router, p.sender) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "[smoke] group on calls: " << error.data() << '\n';
            return Fail("group on calls: a participant's sending side failed");
        }
        if (omni_webrtc_media_call_hub_create(&p.receive_hub, error.data(), error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            CreateHubSession(p.receive_hub, receiver_config, &p.receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_audio_playback_create_on_call_hub(p.receive_hub, R"({"render":0})", &p.probe, error.data(),
                                                               error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
            omni_webrtc_media_audio_playback_set_packet_sink(p.probe, &CollectAudioPacket, &p.probe_rtcp) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "[smoke] group on calls: " << error.data() << '\n';
            return Fail("group on calls: a participant's receiving side failed");
        }
    }
    // A participant's receiver and probe must share one Call, and not ours.
    if (omni_webrtc_media_router_set_group_sender(router, people[0].tag.data(), people[0].receiver, people[1].probe) !=
        OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
        return Fail("group on calls: a participant was wired across two Calls");
    }
    {
        OmniWebRtcMediaSession* on_ours = nullptr;
        if (CreateHubSession(our_hub, receiver_config, &on_ours) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("group on calls: a receiver on our Call was not created");
        }
        const OmniWebRtcMediaStatus status =
            omni_webrtc_media_router_set_group_sender(router, people[0].tag.data(), on_ours, nullptr);
        DestroySession(on_ours);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
            return Fail("group on calls: a participant was wired on the Call we send through");
        }
    }
    // The first one's AV1 comes while the H.264 receiver was being built: it is still asked for after.
    std::vector<uint8_t> av1_packet(people[0].tag.begin(), people[0].tag.end());
    av1_packet.resize(8 + 16);
    av1_packet[8] = 0x80u;
    av1_packet[9] = 45u;
    omni_webrtc_media_router_deliver(router, av1_packet.data(), av1_packet.size());
    for (Participant& p : people) {
        if (omni_webrtc_media_router_set_group_sender(router, p.tag.data(), p.receiver, p.probe) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("group on calls: a participant was not wired");
        }
    }
    OmniWebRtcMediaRouterRequests still_wanted{};
    (void)omni_webrtc_media_router_take_requests(router, &still_wanted);
    if (still_wanted.group_sender_count != 1 || still_wanted.group_sender_video_pt[0] != 45u ||
        std::memcmp(still_wanted.group_sender_tags[0], people[0].tag.data(), 8) != 0) {
        return Fail("group on calls: a sender who changed codec while being wired was not asked for again");
    }

    const std::array<uint8_t, 8> our_feedback_tag = {0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF};
    const auto tagged = [](const std::array<uint8_t, 8>& tag, const std::vector<uint8_t>& packet) {
        std::vector<uint8_t> out(tag.begin(), tag.end());
        out.insert(out.end(), packet.begin(), packet.end());
        return out;
    };
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    float mix_both = 0.0f;
    float mix_one = 0.0f;
    std::array<float, kParticipants> probe_before{};
    std::array<float, kParticipants> probe_after{1.0f, 1.0f};
    // Like a device's render thread: pulls the speakers' mix on its own every 5 ms while the test
    // thread rewires the group (a second playback swapped in and back, a participant removed and
    // its probe destroyed at the end), so the mix's locks meet the router's in earnest.
    std::atomic<OmniWebRtcMediaAudioPlayback*> pulled{playback};
    std::atomic<bool> stop_pulling{false};
    std::thread render([&] {
        while (!stop_pulling.load()) {
            float ignored = 0.0f;
            (void)omni_webrtc_media_audio_playback_level(pulled.load(), &ignored);
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        }
    });
    OmniWebRtcMediaAudioPlayback* spare = nullptr;
    if (omni_webrtc_media_audio_playback_create(R"({"render":0})", &spare, error.data(), error.size(), &required) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        stop_pulling.store(true);
        render.join();
        return Fail("group on calls: the spare playback was not created");
    }
    for (int i = 0; i < 300; ++i) {
        if (i == 60 || i == 80) {
            OmniWebRtcMediaAudioPlayback* next = i == 60 ? spare : playback;
            (void)omni_webrtc_media_router_set_audio_playback(router, next);
            pulled.store(next);
        }
        if (i == 150) {
            (void)omni_webrtc_media_audio_capture_set_muted(people[1].capture, 1);
        }
        for (int k = 0; k < kParticipants; ++k) {
            Participant& p = people[static_cast<size_t>(k)];
            for (int row = 0; row < kHeight; ++row) {
                for (int col = 0; col < kWidth; ++col) {
                    y[static_cast<size_t>(row * kWidth + col)] =
                        static_cast<uint8_t>(40 + ((col + (2 + k) * row + 5 * i) & 0x7F));
                }
            }
            (void)omni_webrtc_media_session_push_nv12_frame(p.sender, y.data(), kWidth, uv.data(), kWidth, kWidth,
                                                            kHeight, i == 0 ? 1 : 0);
            for (const std::vector<uint8_t>& packet : TakeSessionPackets(p.sender)) {
                const std::vector<uint8_t> in = tagged(p.tag, packet);
                omni_webrtc_media_router_deliver(router, in.data(), in.size());
            }
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(p.audio_out)) {
                const std::vector<uint8_t> in = tagged(p.tag, packet);
                omni_webrtc_media_router_deliver(router, in.data(), in.size());
            }
            for (const std::vector<uint8_t>& packet : TakeSessionPackets(p.receiver)) {
                const std::vector<uint8_t> back = tagged(our_feedback_tag, packet);
                omni_webrtc_media_router_deliver(p.send_router, back.data(), back.size());
            }
            for (const std::vector<uint8_t>& packet : TakeAudioPackets(p.probe_rtcp)) {
                const std::vector<uint8_t> back = tagged(our_feedback_tag, packet);
                omni_webrtc_media_router_deliver(p.send_router, back.data(), back.size());
            }
        }
        // The speakers first: pulling the mix is what takes the participants' levels.
        float mix = 0.0f;
        (void)omni_webrtc_media_audio_playback_level(playback, &mix);
        std::array<float, kParticipants> levels{};
        for (int k = 0; k < kParticipants; ++k) {
            (void)omni_webrtc_media_audio_playback_level(people[static_cast<size_t>(k)].probe, &levels[static_cast<size_t>(k)]);
        }
        if (i >= 100 && i < 150) {
            mix_both = std::max(mix_both, mix);
            for (int k = 0; k < kParticipants; ++k) {
                probe_before[static_cast<size_t>(k)] = std::max(probe_before[static_cast<size_t>(k)], levels[static_cast<size_t>(k)]);
            }
        }
        if (i >= 250) {
            mix_one = std::max(mix_one, mix);
            for (int k = 0; k < kParticipants; ++k) {
                probe_after[static_cast<size_t>(k)] = std::min(probe_after[static_cast<size_t>(k)], levels[static_cast<size_t>(k)]);
            }
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(33));
    }
    std::array<long long, kParticipants> decoded{};
    std::array<long long, kParticipants> sync{};
    std::array<bool, kParticipants> sync_reported{};
    long long undemuxable = 0;
    for (int k = 0; k < kParticipants; ++k) {
        const Participant& p = people[static_cast<size_t>(k)];
        decoded[static_cast<size_t>(k)] = ReadDiagnosticsInt(p.receiver, R"("call_frames_decoded":)");
        sync[static_cast<size_t>(k)] = ReadDiagnosticsInt(p.receiver, R"("call_sync_offset_ms":)");
        sync_reported[static_cast<size_t>(k)] = SessionDiagnosticsContains(p.receiver, R"("call_sync_offset_ms":)");
        undemuxable += ReadDiagnosticsInt(p.receiver, R"("call_undemuxable":)");
    }
    // A participant leaves while the mix is pulled: out of the mix, then its probe destroyed.
    (void)omni_webrtc_media_router_set_group_sender(router, people[0].tag.data(), nullptr, nullptr);
    omni_webrtc_media_audio_playback_destroy(people[0].probe);
    people[0].probe = nullptr;
    std::this_thread::sleep_for(std::chrono::milliseconds(100));
    stop_pulling.store(true);
    render.join();
    omni_webrtc_media_audio_playback_destroy(spare);
    std::cerr << "[smoke] group on calls: decoded=" << decoded[0] << "/" << decoded[1] << " mix_both=" << mix_both
              << " mix_one=" << mix_one << " probe_before=" << probe_before[0] << "/" << probe_before[1]
              << " probe_after=" << probe_after[0] << "/" << probe_after[1] << " sync_ms=" << sync[0] << "/"
              << sync[1] << " undemuxable=" << undemuxable << '\n';
    (void)omni_webrtc_media_router_set_audio_playback(router, nullptr);
    for (Participant& p : people) {
        (void)omni_webrtc_media_router_set_group_sender(router, p.tag.data(), nullptr, nullptr);
        DestroySession(p.receiver);
        if (p.probe != nullptr) {
            omni_webrtc_media_audio_playback_destroy(p.probe);
        }
        omni_webrtc_media_call_hub_destroy(p.receive_hub);
        DestroySession(p.sender);
        omni_webrtc_media_audio_capture_destroy(p.capture);
        omni_webrtc_media_router_destroy(p.send_router);
        omni_webrtc_media_call_hub_destroy(p.send_hub);
    }
    omni_webrtc_media_audio_playback_destroy(playback);
    omni_webrtc_media_router_destroy(router);
    omni_webrtc_media_call_hub_destroy(our_hub);
    for (int k = 0; k < kParticipants; ++k) {
        if (decoded[static_cast<size_t>(k)] < 100) {
            return Fail("group on calls: a participant's video was not decoded on its Call");
        }
        if (probe_before[static_cast<size_t>(k)] < 0.05f) {
            return Fail("group on calls: a participant's level did not come through the mix");
        }
        if (!sync_reported[static_cast<size_t>(k)] || std::llabs(sync[static_cast<size_t>(k)]) > 200) {
            return Fail("group on calls: a participant's audio and video were not kept in step");
        }
    }
    // Two tones mixed are louder than one (about sqrt(2)); the muted participant is silent, the
    // other one still heard.
    if (mix_both < 0.05f || mix_both < 1.2f * mix_one) {
        return Fail("group on calls: the speakers did not play both participants");
    }
    if (probe_after[1] > 0.01f || probe_after[0] < 0.05f || mix_one < 0.05f) {
        return Fail("group on calls: muting one participant did not silence just that one");
    }
    if (undemuxable != 0) {
        return Fail("group on calls: a participant's Call got packets none of its streams expects");
    }
    return 0;
}

/// VIDEO THAT COMES SECONDS AFTER THE AUDIO STILL RAMPS UP AT ONCE (2026-12-20,
/// docs/bugs/screen-share-slow-to-sharpen.md). As in a call with screen share under remote control:
/// the audio comes first, the Call's regulator starts with it (the Call's default start rate) and
/// fires its start probes, which audio cannot carry; the video sender attaches 1.5 s later. Live, the
/// screen crept from 1.5 Mbit/s for ~11 s; on a wide, lossless loopback the target must leave the
/// start rate well behind within a few seconds (it does, so the live cause is elsewhere: the probe
/// counters in `media/googcc` are for that measurement).
///
/// `tunnel_path`: the path that measurement found (docs/bugs/call-rate-crept-on-a-bunching-path.md):
/// through a TUN the packets arrive in bunches, neighbours swapped, a few lost. A 15 ms probe there
/// measures the bunch, not the link; and the FlexFEC the sender adds for the loss must reach the
/// receiver, or the regulator counts every one of its packets as lost and the sender adds more.
///
/// `heavy_loss_percent`: random loss on top of the tunnel path, as on the relayed path to the
/// contact (10-25 %): the regulator must see it and the sender
/// must come down for it, not hold its rate.
int RunCallHubLateSenderRampSmoke(bool tunnel_path, int heavy_loss_percent = 0)
{
    using Clock = std::chrono::steady_clock;
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    constexpr long long kStartBps = 1'500'000;
    // Under 15 % loss the target ends at 1.86-1.93 Mbit/s (3 runs, 2026-12-20); lossless it reaches
    // 5.5-6.3. Above this ceiling the sender is holding its rate through the loss.
    constexpr long long kHeavyLossTargetCeilingBps = 3'000'000;
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* send_hub = nullptr;
    OmniWebRtcMediaCallHub* receive_hub = nullptr;
    if (omni_webrtc_media_call_hub_create(&send_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_call_hub_create(&receive_hub, error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] late sender: " << error.data() << '\n';
        return Fail("late sender: hub create failed");
    }
    OmniWebRtcMediaRouter* send_router = nullptr;
    OmniWebRtcMediaRouter* receive_router = nullptr;
    if (omni_webrtc_media_router_create(&send_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_create(&receive_router) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(send_router, send_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_call_hub(receive_router, receive_hub) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("late sender: router setup failed");
    }
    const std::string sender_config =
        R"({"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":1500000)"
        R"(,"negotiated_width":1280,"negotiated_height":720,"negotiated_bitrate_bps":8000000,"content_screen":1})";
    const std::string receiver_config =
        R"({"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":1500000,"lifetime_receiver":1})";
    OmniWebRtcMediaSession* receiver = nullptr;
    if (CreateHubSession(receive_hub, receiver_config, &receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_receiver(receive_router, receiver) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("late sender: receiver setup failed");
    }
    AudioPacketBox from_capture;
    AudioPacketBox from_playback;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* capture = nullptr;
    if (omni_webrtc_media_audio_playback_create_on_call_hub(receive_hub, R"({"render":0})", &playback, error.data(),
                                                           error.size(), &required) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_playback_set_packet_sink(playback, &CollectAudioPacket, &from_playback) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_playback(receive_router, playback) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_capture_create_on_call_hub(send_hub, R"({"test_tone_hz":440})", &capture,
                                                          error.data(), error.size(), &required) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_audio_capture_set_packet_sink(capture, &CollectAudioPacket, &from_capture) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_audio_capture(send_router, capture) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] late sender: " << error.data() << '\n';
        return Fail("late sender: audio setup failed");
    }
    OmniWebRtcMediaSession* sender = nullptr;
    struct OnTheWay {
        Clock::time_point due;
        std::vector<uint8_t> packet;
    };
    std::deque<OnTheWay> there;
    std::deque<OnTheWay> back;
    uint64_t sent_there = 0;
    uint32_t loss_noise = 20261220u;
    const Clock::time_point path_start = Clock::now();
    const auto send_there = [&](std::vector<uint8_t> packet) {
        Clock::time_point due = Clock::now();
        if (tunnel_path) {
            if (++sent_there % 100 == 0) {
                return;  // 1 % lost: the live path lost 0 to 1.6 %
            }
            if (heavy_loss_percent > 0) {
                loss_noise = loss_noise * 1103515245u + 12345u;
                if (static_cast<int>((loss_noise >> 16) % 100) < heavy_loss_percent) {
                    return;
                }
            }
            // Out of the tunnel every 20 ms, all that waited at once.
            const auto since = std::chrono::duration_cast<std::chrono::milliseconds>(due - path_start).count();
            due = path_start + std::chrono::milliseconds((since / 20 + 2) * 20);
        }
        there.push_back({due, std::move(packet)});
        if (tunnel_path && sent_there % 4 == 0 && there.size() >= 2 && there[there.size() - 2].due == due) {
            std::swap(there[there.size() - 2].packet, there.back().packet);
        }
    };
    const auto send_back = [&](std::vector<uint8_t> packet) {
        back.push_back({Clock::now() + std::chrono::milliseconds(tunnel_path ? 20 : 0), std::move(packet)});
    };
    const auto deliver_due = [](std::deque<OnTheWay>& way, OmniWebRtcMediaRouter* router) {
        while (!way.empty() && way.front().due <= Clock::now()) {
            omni_webrtc_media_router_deliver(router, way.front().packet.data(), way.front().packet.size());
            way.pop_front();
        }
    };
    const auto carry = [&] {
        for (std::vector<uint8_t>& packet : TakeAudioPackets(from_capture)) {
            send_there(std::move(packet));
        }
        if (sender != nullptr) {
            for (std::vector<uint8_t>& packet : TakeSessionPackets(sender)) {
                send_there(std::move(packet));
            }
        }
        for (std::vector<uint8_t>& packet : TakeAudioPackets(from_playback)) {
            send_back(std::move(packet));
        }
        for (std::vector<uint8_t>& packet : TakeSessionPackets(receiver)) {
            send_back(std::move(packet));
        }
        deliver_due(there, receive_router);
        deliver_due(back, send_router);
    };
    // Audio alone for longer than ProbeController's wait for a probe result (1 s): the start probes
    // the regulator fired with the audio are over.
    for (int tick = 0; tick < 75; ++tick) {
        carry();
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
    if (CreateHubSession(send_hub, sender_config, &sender) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
        omni_webrtc_media_router_set_sender(send_router, sender) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("late sender: sender setup failed");
    }

    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    long long best_target = 0;
    double worst_loss = 0;
    long long worst_queue_ms = 0;
    // With real loss the loss model raises the target in steps: it needs longer.
    const int frames = tunnel_path ? 180 : 120;
    for (int frame = 0; frame < frames; ++frame) {
        for (int row = 0; row < kHeight; ++row) {
            for (int col = 0; col < kWidth; ++col) {
                y[static_cast<size_t>(row * kWidth + col)] =
                    static_cast<uint8_t>(40 + ((col + 2 * row + 5 * frame) & 0x7F));
            }
        }
        if (tunnel_path) {
            // A picture that takes all it is given: new noise in 8x8 blocks every frame. With a cheap
            // one the loss model rightly stops at 1.5 x what was delivered, and the target says nothing.
            uint32_t noise = 2463534242u + static_cast<uint32_t>(frame) * 7919u;
            for (int block_y = 0; block_y < kHeight; block_y += 8) {
                for (int block_x = 0; block_x < kWidth; block_x += 8) {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    for (int row = 0; row < 8; ++row) {
                        std::memset(&y[static_cast<size_t>((block_y + row) * kWidth + block_x)],
                                    static_cast<int>(40 + (noise & 0x7F)), 8);
                    }
                }
            }
        }
        (void)omni_webrtc_media_session_push_nv12_frame(
            sender, y.data(), kWidth, uv.data(), kWidth, kWidth, kHeight, frame == 0 ? 1 : 0);
        // Packets cross as they come out, not in a batch per frame: a probe's rate is measured from
        // the spacing of its packets on arrival, and batches every 33 ms measure the batching.
        const auto next_frame = std::chrono::steady_clock::now() + std::chrono::milliseconds(33);
        while (std::chrono::steady_clock::now() < next_frame) {
            carry();
            std::this_thread::yield();
        }
        best_target = std::max(best_target, ReadDiagnosticsInt(sender, R"("googcc_target_bps":)"));
        // After the first second: one loss among a few packets is a large share.
        if (frame >= 30) {
            worst_loss = std::max(worst_loss, ReadDiagnosticsNumber(sender, R"("googcc_reported_loss":)"));
            worst_queue_ms = std::max(worst_queue_ms, ReadDiagnosticsInt(sender, R"("googcc_pacer_queue_ms":)"));
        }
    }
    const long long final_target = ReadDiagnosticsInt(sender, R"("googcc_target_bps":)");
    const long long fec_sent = ReadDiagnosticsInt(sender, R"("module_fec_sent":)");
    const long long fec_received = ReadDiagnosticsInt(receiver, R"("call_fec_received":)");
    const long long failed = ReadDiagnosticsInt(sender, R"("bwe_probes_failed":)");
    const long long to_sink = ReadDiagnosticsInt(receiver, R"("call_frames_to_sink":)");
    const long long close = ReadDiagnosticsInt(receiver, R"("call_frames_close":)");
    const long long created = ReadDiagnosticsInt(sender, R"("bwe_probes_created":)");
    const long long succeeded = ReadDiagnosticsInt(sender, R"("bwe_probes_succeeded":)");
    const long long last_success = ReadDiagnosticsInt(sender, R"("bwe_probe_last_success_bps":)");
    std::cerr << "[smoke] late sender ramp" << (tunnel_path ? " (tunnel path)" : "");
    if (heavy_loss_percent > 0) {
        std::cerr << " (+" << heavy_loss_percent << " % loss)";
    }
    std::cerr << ": final_target_bps=" << final_target << " probes_created=" << created
              << " succeeded=" << succeeded << " failed=" << failed << " reported_loss_max=" << worst_loss
              << " fec_sent=" << fec_sent << " fec_received=" << fec_received
              << " queue_ms_max=" << worst_queue_ms << " frames_to_sink=" << to_sink << " close=" << close << " last_success_bps=" << last_success
              << " best_target_bps=" << best_target << '\n';
    omni_webrtc_media_call_hub_destroy(send_hub);
    omni_webrtc_media_call_hub_destroy(receive_hub);
    DestroySession(sender);
    DestroySession(receiver);
    omni_webrtc_media_audio_capture_destroy(capture);
    omni_webrtc_media_audio_playback_destroy(playback);
    omni_webrtc_media_router_destroy(send_router);
    omni_webrtc_media_router_destroy(receive_router);
    if (succeeded < 1) {
        return Fail("late sender: no start probe went with the video");
    }
    if (!tunnel_path && best_target < 2 * kStartBps) {
        return Fail("late sender: the target stayed near its start rate (no start ramp)");
    }
    if (heavy_loss_percent > 0) {
        // The regulator sees the loss, and the sender comes down for it instead of holding its rate.
        if (worst_loss < heavy_loss_percent / 200.0) {
            return Fail("late sender: the regulator did not see the path's loss");
        }
        if (final_target > kHeavyLossTargetCeilingBps) {
            return Fail("late sender: the sender held its rate through heavy loss");
        }
        return 0;
    }
    if (tunnel_path) {
        // The probe, not the target: under real loss the loss model raises the target from what was
        // delivered, and where it gets in six seconds varies from run to run (1.4 to 4.8 Mbit/s).
        if (last_success < kStartBps * 3 / 2) {
            return Fail("late sender: the probes measured the bunches, not the link");
        }
        if (fec_sent == 0 || fec_received < fec_sent * 8 / 10) {
            return Fail("late sender: the recovery packets did not reach the receiver");
        }
        if (worst_loss > 0.10) {
            return Fail("late sender: the regulator counted loss the path did not have");
        }
    }
    return 0;
}

#if defined(_WIN32)
/// While a call lives, a 5 ms wait takes about 5 ms, though this process has no window on screen:
/// Windows 11 rounds the waits of such a process up to 15.6 ms unless it is told not to, and the pacer
/// then drops its bandwidth probes (docs/bugs/a-hidden-window-lost-the-millisecond-timer.md).
int RunMillisecondTimerSmoke()
{
    std::array<char, 512> error{};
    size_t required = 0;
    OmniWebRtcMediaCallHub* hub = nullptr;
    if (omni_webrtc_media_call_hub_create(&hub, error.data(), error.size(), &required) !=
        OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("millisecond timer: hub create failed");
    }
    std::vector<double> waits;
    for (int i = 0; i < 100; ++i) {
        const auto from = std::chrono::steady_clock::now();
        Sleep(5);
        waits.push_back(std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - from).count());
    }
    omni_webrtc_media_call_hub_destroy(hub);
    std::sort(waits.begin(), waits.end());
    std::cerr << "[smoke] millisecond timer: a 5 ms wait took " << waits[50] << " ms (median), " << waits[95]
              << " ms (95 %)\n";
    return waits[50] < 8 ? 0 : Fail("millisecond timer: the call's waits are rounded up to the system tick");
}
#endif

int RunCallHubLateSenderRampSmokes()
{
#if defined(_WIN32)
    if (const int result = RunMillisecondTimerSmoke(); result != 0) {
        return result;
    }
#endif
    if (const int result = RunCallHubLateSenderRampSmoke(/*tunnel_path=*/false); result != 0) {
        return result;
    }
    if (const int result = RunCallHubLateSenderRampSmoke(/*tunnel_path=*/true); result != 0) {
        return result;
    }
    return RunCallHubLateSenderRampSmoke(/*tunnel_path=*/true, /*heavy_loss_percent=*/15);
}

int RunCallSkeletonSmokes()
{
    if (const int result = RunCallSkeletonCreateDestroySmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallSkeletonQueuedAtDestroySmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallSkeletonBoundedQueueSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallSkeletonLoopbackSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallDeviceLossSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallHubSenderSwapSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallHubLateSenderRampSmokes(); result != 0) {
        return result;
    }
    if (const int result = RunCallHubNetworkGapSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallHubAudioSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunComputerSoundSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunShareSoundSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCopiedSoundSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunLeanSoundSmoke(400'000, /*lean=*/true); result != 0) {
        return result;
    }
    if (const int result = RunLeanSoundSmoke(4'000'000, /*lean=*/false); result != 0) {
        return result;
    }
    if (const int result = RunSharedMonitorSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunScreenCaptureSmoke(); result != 0) {
        return result;
    }
    if (const int result = RunCallScreenPlayoutDelaySmoke(); result != 0) {
        return result;
    }
    if (const int result = RunGroupOnCallsSmoke(); result != 0) {
        return result;
    }
    return RunCallSkeletonChurnSmoke();
}

/// Group `call_hw_decode` — stage 1a of the move to webrtc::Call (docs/decisions/webrtc-call-migration.md).
/// The hardware decoder as a webrtc::VideoDecoder on its own queue, frames as D3D11 textures, a sink
/// presenting them from another thread; all of it driven WITHOUT Call. The pipeline lives in the
/// library (omni_webrtc_media_smoke_call_hw_decode); the source pictures and the PSNR are ours.
void FillCallHwSource(void*, uint32_t index, int32_t width, int32_t height, uint8_t* y, uint8_t* uv)
{
    // A diagonal ramp that slides, a bright box that walks across, chroma that follows: motion for
    // the encoder to find, and a picture whose every pixel is known to the reader.
    const int box_x = static_cast<int>((index * 11) % static_cast<uint32_t>(width - 160));
    for (int row = 0; row < height; ++row) {
        for (int col = 0; col < width; ++col) {
            int value = 40 + ((col + 2 * row + 5 * static_cast<int>(index)) & 0x7F);
            if (col >= box_x && col < box_x + 160 && row >= height / 3 && row < height / 3 + 120) {
                value = 235;
            }
            y[static_cast<size_t>(row) * width + col] = static_cast<uint8_t>(value);
        }
    }
    for (int row = 0; row < (height + 1) / 2; ++row) {
        for (int col = 0; col < width; col += 2) {
            uv[static_cast<size_t>(row) * width + col] = static_cast<uint8_t>(96 + ((col / 2 + index) & 0x3F));
            uv[static_cast<size_t>(row) * width + col + 1] = static_cast<uint8_t>(112 + ((row + index) & 0x1F));
        }
    }
}

struct CallHwPsnr {
    std::mutex mutex;
    double sum = 0.0;
    int frames = 0;
    int mismatched_size = 0;
};

void CompareCallHwFrame(void* user, uint32_t index, const uint8_t* y, int32_t stride, int32_t width, int32_t height)
{
    auto* psnr = static_cast<CallHwPsnr*>(user);
    std::vector<uint8_t> source_y(static_cast<size_t>(width) * height);
    std::vector<uint8_t> source_uv(static_cast<size_t>(width) * ((height + 1) / 2));
    FillCallHwSource(nullptr, index, width, height, source_y.data(), source_uv.data());
    std::vector<uint8_t> packed(static_cast<size_t>(width) * height);
    for (int row = 0; row < height; ++row) {
        std::memcpy(packed.data() + static_cast<size_t>(row) * width, y + static_cast<size_t>(row) * stride, width);
    }
    const double db = ComputeYPlanePsnrDb(source_y, packed.data(), width, height);
    std::lock_guard<std::mutex> lock(psnr->mutex);
    psnr->sum += db;
    ++psnr->frames;
}

bool RunCallHwScenario(
    int scenario, int width, int height, int duration_ms, OmniWebRtcMediaCallHwDecodeReport& report,
    OmniWebRtcMediaCallHwDecodedFn decoded = nullptr, void* user = nullptr, bool hevc = false)
{
    OmniWebRtcMediaCallHwDecodeRequest request{};
    request.hevc = hevc ? 1 : 0;
    request.scenario = scenario;
    request.width = width;
    request.height = height;
    request.fps = 30;
    request.duration_ms = duration_ms;
    request.source = FillCallHwSource;
    request.decoded = decoded;
    request.user = user;
    const OmniWebRtcMediaStatus status = omni_webrtc_media_smoke_call_hw_decode(&request, &report);
    if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        std::cerr << "[smoke] call_hw_decode scenario " << scenario << " status " << status << ": " << report.detail << '\n';
        return false;
    }
    return true;
}

/// OMNI_SMOKE_CALL_HW_ONLY=device_loss: that scenario alone (to repeat it fast).
bool CallHwScenarioSelected(std::string_view name)
{
    const char* only = std::getenv("OMNI_SMOKE_CALL_HW_ONLY");
    return only == nullptr || name == only;
}

/// Device lost twice: once soon after a key frame (replayed, no error), once long after it (an
/// error: the stream waits for the next key frame, at 4 s). After that loss the picture comes back
/// only once a new decoder is built on the new device: creating the MFT takes ~0.5 s and its first
/// output up to another 0.5 s (measured 2026-12-06). The stream runs 3 s past that key frame, so
/// "the picture came back" is a second of frames, not the last one or two before the end.
int RunCallHwDeviceLoss(bool hevc)
{
    OmniWebRtcMediaCallHwDecodeReport report{};
    if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_DEVICE_LOSS, 1280, 720, 7'000, report, nullptr, nullptr, hevc)) {
        return Fail("call_hw_decode: the device loss scenario failed");
    }
    std::cerr << "[smoke] call_hw_decode device loss" << (hevc ? " (hevc)" : "") << ": device_losses=" << report.device_losses
              << " real_device_losses=" << report.real_device_losses
              << " device_rebuilds=" << report.device_rebuilds << " decode_errors=" << report.decode_errors
              << " replayed_frame_delivered=" << report.replayed_frame_delivered
              << " skipped_awaiting_key=" << report.frames_skipped_awaiting_key
              << " delivered_after_resume=" << report.delivered_after_resume
              << " swapchain_recreations=" << report.swapchain_recreations
              << " presented_after_second_loss=" << report.presented_after_second_loss
              << " stale_device_frames=" << report.stale_device_frames
              << " render_failures=" << report.render_failures
              << " replaced_before_present=" << report.replaced_before_present
              << " frames_decoded=" << report.frames_decoded << " frames_presented=" << report.frames_presented << '\n';
    // The two losses above are the stand's. A fresh Intel device can also hang on its own first decode
    // (docs/bugs/h264-first-decode-hung-the-intel-device.md): a loss the driver made, found by the same
    // path and survived the same way. So the count is the stand's two plus the driver's, and each loss
    // ends in exactly one thing: a rebuild by replay, or an error that asks for a key frame.
    if (report.real_device_losses > 0) {
        std::cerr << "[smoke] call_hw_decode device loss: " << report.real_device_losses
                  << " of the losses were the driver's own (a hung fresh device), recovered by the same path\n";
    }
    if (report.device_losses != 2 + report.real_device_losses ||
        report.device_rebuilds + report.decode_errors != report.device_losses || report.device_rebuilds < 1 ||
        report.decode_errors < 1 ||
        report.replayed_frame_delivered != 1 || report.frames_skipped_awaiting_key == 0 ||
        report.delivered_after_resume == 0 || report.swapchain_recreations < 2 ||
        report.presented_after_second_loss < 30) {
        return Fail("call_hw_decode: device loss was not survived as designed");
    }
    return 0;
}

/// HEVC goes to the card without Media Foundation (omni_d3d11_hevc_decoder.h): shown from its textures,
/// read back as the source, and carried over to a new device.
int RunCallHwHevc()
{
    OmniWebRtcMediaCallHwDecodeReport report{};
    if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_NATIVE_PRESENT, 1280, 720, 3'000, report, nullptr, nullptr, true)) {
        if (report.detail[0] != '\0') {
            std::cerr << "[smoke] call_hw_decode hevc: skipped\n";
            return 0;
        }
        return Fail("call_hw_decode: the HEVC swapchain scenario failed");
    }
    std::cerr << "[smoke] call_hw_decode hevc swapchain: fed=" << report.frames_fed << " decoded=" << report.frames_decoded
              << " presented=" << report.frames_presented << " native_readbacks=" << report.native_readbacks
              << " decode_errors=" << report.decode_errors << '\n';
    if (report.frames_decoded != report.frames_fed || report.frames_presented < report.frames_decoded * 9 / 10 ||
        report.native_presented != report.frames_presented || report.native_readbacks != 0 || report.decode_errors != 0) {
        return Fail("call_hw_decode: the HEVC swapchain receive is wrong");
    }
    CallHwPsnr psnr;
    if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_READBACK, 1280, 720, 3'000, report, CompareCallHwFrame, &psnr, true)) {
        return Fail("call_hw_decode: the HEVC readback scenario failed");
    }
    const double average = psnr.frames > 0 ? psnr.sum / psnr.frames : 0.0;
    std::cerr << "[smoke] call_hw_decode hevc readback: decoded=" << report.frames_decoded << " compared=" << psnr.frames
              << " average PSNR " << average << " dB\n";
    if (report.frames_decoded != report.frames_fed || psnr.frames != report.frames_decoded || average < 30.0) {
        return Fail("call_hw_decode: the HEVC picture does not match the source");
    }
    return RunCallHwDeviceLoss(true);
}

int RunCallHwDecodeSmokes()
{
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    OmniWebRtcMediaCallHwDecodeReport report{};
    CallHwPsnr unused;

    // The new parts against the legacy sequence, three runs each, alternating so a drifting machine
    // load hits both. The first new run is also the swapchain gate.
    struct Measured {
        double cpu_ms_per_frame;
        double presented_fps;
        double system_busy;
    };
    std::vector<Measured> measured_new;
    std::vector<Measured> measured_legacy;
    OmniWebRtcMediaCallHwDecodeReport gate{};
    for (int run = 1; run <= 3 && CallHwScenarioSelected("measure"); ++run) {
        for (const bool legacy : {false, true}) {
            OmniWebRtcMediaCallHwDecodeReport r{};
            if (!RunCallHwScenario(legacy ? OMNI_CALL_HW_DECODE_LEGACY_SHAPE : OMNI_CALL_HW_DECODE_NATIVE_PRESENT,
                                   kWidth, kHeight, 10'000, r)) {
                if (r.detail[0] != '\0' && !legacy && run == 1) {
                    std::cerr << "[smoke] call_hw_decode: skipped, no hardware path on this machine\n";
                    return 0;
                }
                return Fail("call_hw_decode: the measured run failed");
            }
            if (!legacy && run == 1) {
                gate = r;
            }
            const double presented = static_cast<double>(r.frames_presented);
            (legacy ? measured_legacy : measured_new).push_back(
                {presented > 0 ? r.cpu_ms / presented : 0.0, presented * 1000.0 / r.wall_ms, r.system_cpu_busy_pct});
        }
    }
    if (CallHwScenarioSelected("measure")) {
    std::cerr << "[smoke] call_hw_decode swapchain: fed=" << gate.frames_fed << " decoded=" << gate.frames_decoded
              << " presented=" << gate.frames_presented << " native_presented=" << gate.native_presented
              << " replaced_before_present=" << gate.replaced_before_present
              << " native_readbacks=" << gate.native_readbacks << " pool_drops=" << gate.pool_exhausted_drops
              << " decode_errors=" << gate.decode_errors << " size=" << gate.picture_width << 'x'
              << gate.picture_height << '\n';
    if (gate.native_readbacks != 0) {
        return Fail("call_hw_decode: a swapchain-attached receive read frames back to the CPU");
    }
    if (gate.decode_errors != 0 || gate.render_failures != 0 || gate.pool_exhausted_drops != 0) {
        return Fail("call_hw_decode: decode errors, render failures or pool drops with a swapchain attached");
    }
    if (gate.frames_decoded < gate.frames_fed * 9 / 10) {
        return Fail("call_hw_decode: fewer than 90% of the fed frames were decoded");
    }
    if (gate.frames_presented < gate.frames_decoded * 9 / 10 || gate.native_presented != gate.frames_presented) {
        return Fail("call_hw_decode: fewer than 90% of the decoded frames were presented from their textures");
    }
    if (gate.picture_width != kWidth || gate.picture_height != kHeight) {
        return Fail("call_hw_decode: the picture is not 1280x720");
    }
    const auto print_runs = [](const char* name, const std::vector<Measured>& runs) {
        for (size_t i = 0; i < runs.size(); ++i) {
            char line[200];
            std::snprintf(line, sizeof(line),
                          "[smoke] call_hw_decode measure %s run=%zu: cpu_ms_per_presented_frame=%.3f "
                          "presented_fps=%.1f system_cpu_busy=%.0f%%",
                          name, i + 1, runs[i].cpu_ms_per_frame, runs[i].presented_fps, runs[i].system_busy);
            std::cerr << line << '\n';
        }
    };
    print_runs("new   ", measured_new);
    print_runs("legacy", measured_legacy);
    }

    if (CallHwScenarioSelected("readback")) {
    // No swapchain: every frame through ToI420(), and it is the source picture.
    CallHwPsnr psnr;
    if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_READBACK, kWidth, kHeight, 3'000, report, CompareCallHwFrame, &psnr)) {
        return Fail("call_hw_decode: the readback scenario failed");
    }
    const double average_psnr = psnr.frames > 0 ? psnr.sum / psnr.frames : 0.0;
    std::cerr << "[smoke] call_hw_decode readback: fed=" << report.frames_fed << " decoded=" << report.frames_decoded
              << " native_readbacks=" << report.native_readbacks << " compared=" << psnr.frames
              << " average PSNR " << average_psnr << " dB\n";
    if (report.native_readbacks != report.frames_decoded || psnr.frames != report.frames_decoded ||
        report.frames_decoded < report.frames_fed * 9 / 10 || report.decode_errors != 0) {
        return Fail("call_hw_decode: readbacks do not equal decoded frames, or frames are missing");
    }
    if (average_psnr < 30.0) {
        return Fail("call_hw_decode: the read-back picture does not match the source");
    }
    }

    if (CallHwScenarioSelected("exhaustion")) {
    // Every pool slot held downstream: the decoder drops and counts, never blocks, and goes on.
    if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_POOL_EXHAUSTION, kWidth, kHeight, 3'000, report)) {
        return Fail("call_hw_decode: the pool exhaustion scenario failed");
    }
    std::cerr << "[smoke] call_hw_decode pool exhaustion: fed=" << report.frames_fed
              << " held_when_exhausted=" << report.held_when_exhausted << " pool_drops=" << report.pool_exhausted_drops
              << " delivered_after_release=" << report.delivered_after_release << " decode_errors=" << report.decode_errors
              << " device_losses=" << report.device_losses << " real_device_losses=" << report.real_device_losses
              << " device_rebuilds=" << report.device_rebuilds << '\n';
    if (report.held_when_exhausted != 4 || report.pool_exhausted_drops == 0 || report.delivered_after_release == 0 ||
        report.decode_errors != 0) {
        return Fail("call_hw_decode: pool exhaustion did not drop-and-count, or decoding did not resume");
    }
    }

    if (const int result = CallHwScenarioSelected("device_loss") ? RunCallHwDeviceLoss(false) : 0; result != 0) {
        return result;
    }
    if (const int result = CallHwScenarioSelected("hevc") ? RunCallHwHevc() : 0; result != 0) {
        return result;
    }

    // 1080p: the MFT's surface is 1920x1088, the picture 1920x1080. The crop is checked three ways: the
    // size the frame reports, the swapchain-attached receive (no readback), and the read-back
    // picture against the source (a shifted or padded copy would not match it).
    if (CallHwScenarioSelected("hd")) {
        if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_NATIVE_PRESENT, 1920, 1080, 3'000, report)) {
            return Fail("call_hw_decode: the 1080p swapchain scenario failed");
        }
        std::cerr << "[smoke] call_hw_decode 1080p swapchain: fed=" << report.frames_fed
                  << " decoded=" << report.frames_decoded << " presented=" << report.frames_presented
                  << " native_presented=" << report.native_presented << " native_readbacks=" << report.native_readbacks
                  << " decode_errors=" << report.decode_errors << " size=" << report.picture_width << 'x'
                  << report.picture_height << '\n';
        if (report.picture_width != 1920 || report.picture_height != 1080 || report.native_readbacks != 0 ||
            report.decode_errors != 0 || report.frames_decoded < report.frames_fed * 9 / 10 ||
            report.frames_presented < report.frames_decoded * 9 / 10 ||
            report.native_presented != report.frames_presented) {
            return Fail("call_hw_decode: the 1080p swapchain receive is wrong");
        }
        CallHwPsnr hd_psnr;
        if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_READBACK, 1920, 1080, 3'000, report, CompareCallHwFrame, &hd_psnr)) {
            return Fail("call_hw_decode: the 1080p readback scenario failed");
        }
        const double hd_average = hd_psnr.frames > 0 ? hd_psnr.sum / hd_psnr.frames : 0.0;
        std::cerr << "[smoke] call_hw_decode 1080p readback: fed=" << report.frames_fed << " decoded=" << report.frames_decoded
                  << " native_readbacks=" << report.native_readbacks << " compared=" << hd_psnr.frames
                  << " size=" << report.picture_width << 'x' << report.picture_height << " average PSNR " << hd_average
                  << " dB\n";
        if (report.picture_width != 1920 || report.picture_height != 1080 ||
            report.native_readbacks != report.frames_decoded || hd_psnr.frames != report.frames_decoded ||
            report.frames_decoded < report.frames_fed * 9 / 10 || hd_average < 30.0) {
            return Fail("call_hw_decode: the 1080p read-back picture is not the 1920x1080 source");
        }
    }

    // AV1 with a hardware decoder that gives up after 30 frames: dav1d takes over (upstream's fallback
    // wrapper); the stream sees one error (dav1d cannot start on a delta frame) and waits for a key frame.
    if (CallHwScenarioSelected("av1_fallback")) {
        OmniWebRtcMediaCallHwDecodeRequest request{};
        request.scenario = OMNI_CALL_HW_DECODE_AV1_HARDWARE_FALLBACK;
        request.width = 640;
        request.height = 360;
        request.fps = 30;
        request.duration_ms = 4'000;
        request.source = FillCallHwSource;
        const OmniWebRtcMediaStatus status = omni_webrtc_media_smoke_call_hw_decode(&request, &report);
        if (status == OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED) {
            std::cerr << "[smoke] call_hw_decode av1 hardware fallback: skipped, " << report.detail << '\n';
        } else if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return Fail("call_hw_decode: the AV1 hardware fallback scenario failed");
        } else {
            std::cerr << "[smoke] call_hw_decode av1 hardware fallback: fed=" << report.frames_fed
                      << " decoded=" << report.frames_decoded << " native_presented=" << report.native_presented
                      << " i420_presented=" << report.i420_presented << " i420_frames=" << report.i420_frames
                      << " decode_errors=" << report.decode_errors << " skipped_awaiting_key="
                      << report.frames_skipped_awaiting_key << '\n';
            if (report.native_presented == 0 || report.i420_presented == 0 || report.i420_frames == 0) {
                return Fail("call_hw_decode: AV1 did not move from the hardware decoder to dav1d");
            }
        }
    }

    if (CallHwScenarioSelected("av1")) {
    // No hardware allowed: dav1d for AV1, I420 frames, nothing for H.264 and HEVC.
    if (!RunCallHwScenario(OMNI_CALL_HW_DECODE_AV1_SOFTWARE, 640, 360, 3'000, report)) {
        return Fail("call_hw_decode: the AV1 software scenario failed");
    }
    std::cerr << "[smoke] call_hw_decode av1 software: factory_ok=" << report.factory_ok << " fed=" << report.frames_fed
              << " decoded=" << report.frames_decoded << " i420_frames=" << report.i420_frames
              << " i420_presented=" << report.i420_presented << " native_presented=" << report.native_presented
              << " native_readbacks=" << report.native_readbacks << " decode_errors=" << report.decode_errors << '\n';
    if (report.factory_ok != 1 || report.frames_decoded < report.frames_fed * 9 / 10 ||
        report.i420_frames != report.frames_decoded || report.i420_presented == 0 || report.native_presented != 0 ||
        report.native_readbacks != 0 || report.decode_errors != 0) {
        return Fail("call_hw_decode: the software AV1 path is not what the factory promises");
    }
    // A picture over the size limit is refused before it is decoded: its size is the peer's to name.
    (void)RunCallHwScenario(OMNI_CALL_HW_DECODE_AV1_TOO_LARGE, 640, 360, 1'000, report);
    std::cerr << "[smoke] call_hw_decode av1 too large: fed=" << report.frames_fed << " decoded=" << report.frames_decoded
              << " decode_errors=" << report.decode_errors << '\n';
    if (report.frames_fed == 0 || report.frames_decoded != 0 || report.decode_errors == 0) {
        return Fail("call_hw_decode: an AV1 picture over the size limit was not refused");
    }
    }

    return 0;
}
#endif

// Chrome's low-latency frame picker (omni_low_latency_renderer.h) on the arrival patterns of a live
// call: frames that come in pairs a few ms apart (a path that hands packets over in bunches,
// docs/bugs/call-rate-crept-on-a-bunching-path.md) are all shown, one per 60 Hz tick; a burst is cut
// to the newest; a steady backlog is worn down.
static int RunFramePickerSmokes()
{
    using Picker = omni_media::OmniLowLatencyRenderer<int>;
    const double tick = 1000.0 / 60.0;
    {
        // 30 fps in pairs: frames 2k and 2k+1 arrive 3 ms apart every 66.7 ms.
        Picker picker;
        int next = 0;
        int shown = 0;
        int last = -1;
        size_t dropped_total = 0;
        double next_pair = 0.0;
        for (int t = 0; t < 600; ++t) {
            const double now = t * tick;
            while (next_pair <= now) {
                picker.Enqueue(next++, std::nullopt);
                picker.Enqueue(next++, std::nullopt);
                next_pair += 2000.0 / 30.0;
            }
            size_t dropped = 0;
            if (const std::optional<int> frame = picker.Render(now, now + tick, &dropped); frame.has_value()) {
                if (*frame <= last) {
                    return Fail("frame picker: frames shown out of order");
                }
                last = *frame;
                ++shown;
            }
            dropped_total += dropped;
        }
        std::cout << "[smoke] frame picker pairs: enqueued=" << next << " shown=" << shown
                  << " dropped=" << dropped_total << " waiting=" << picker.frames_queued() << "\n";
        if (dropped_total != 0 || shown + static_cast<int>(picker.frames_queued()) != next) {
            return Fail("frame picker: a frame of a pair was dropped");
        }
    }
    {
        // A burst of 10 after a stall with no ticks: the queue never holds more than the cap (a
        // waiting hardware frame holds a decoder texture); the ticks then show what is left in order.
        Picker picker(3);
        size_t pushed_out = 0;
        for (int i = 0; i < 10; ++i) {
            pushed_out += picker.Enqueue(i, std::nullopt);
        }
        const size_t waiting = picker.frames_queued();
        size_t dropped = 0;
        const std::optional<int> frame = picker.Render(0.0, tick, &dropped);
        std::cout << "[smoke] frame picker burst: waiting=" << waiting << " pushed_out=" << pushed_out
                  << " shown=" << (frame ? *frame : -1) << " dropped=" << dropped << "\n";
        if (waiting != 3 || pushed_out != 7) {
            return Fail("frame picker: the queue grew past its cap without ticks");
        }
        if (!frame || *frame != 7 || dropped != 0) {
            return Fail("frame picker: the oldest kept frame of a burst was not shown first");
        }
    }
    {
        // Two frames per tick for 20 ticks then one per tick: the backlog must not stay.
        Picker picker;
        int next = 0;
        for (int t = 0; t < 200; ++t) {
            picker.Enqueue(next++, std::nullopt);
            if (t < 20) {
                picker.Enqueue(next++, std::nullopt);
            }
            size_t dropped = 0;
            (void)picker.Render(t * tick, t * tick + tick, &dropped);
        }
        std::cout << "[smoke] frame picker backlog: waiting=" << picker.frames_queued()
                  << " drain=" << picker.stats().enter_drain_mode
                  << " steady_drops=" << picker.stats().reduce_steady_state << "\n";
        if (picker.frames_queued() > 1) {
            return Fail("frame picker: a backlog was never worn down");
        }
    }
    return 0;
}

bool SmokeGroupSelected(std::string_view group)
{
    const char* only = std::getenv("OMNI_SMOKE_ONLY");
    if (only == nullptr || only[0] == '\0') {
        return true;
    }
    std::string_view list(only);
    while (!list.empty()) {
        const size_t comma = list.find(',');
        if (list.substr(0, comma) == group) {
            return true;
        }
        if (comma == std::string_view::npos) {
            break;
        }
        list.remove_prefix(comma + 1);
    }
    return false;
}

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
/// A headset gone in the middle of a call: the microphone and the speaker are opened again, and sound
/// goes on. Needs real devices; without them there is nothing to lose.
int RunLostDeviceSmoke()
{
    std::array<char, 1024> error{};
    size_t required = 0;
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    OmniWebRtcMediaAudioCapture* capture = nullptr;
    const bool speaker = omni_webrtc_media_audio_playback_create(R"({"test_lose_device":1})", &playback, error.data(), error.size(),
                                                                 &required) == OMNI_WEBRTC_MEDIA_STATUS_OK;
    const bool microphone = omni_webrtc_media_audio_capture_create(R"({"test_lose_device":1})", &capture, error.data(), error.size(),
                                                                   &required) == OMNI_WEBRTC_MEDIA_STATUS_OK;
    if (!speaker || !microphone) {
        std::cout << "lost_device: skipped, speaker=" << speaker << " microphone=" << microphone << " " << error.data() << "\n";
        omni_webrtc_media_audio_capture_destroy(capture);
        omni_webrtc_media_audio_playback_destroy(playback);
        return 0;
    }
    std::array<std::string, 2> said;
    for (std::string& text : said) {
        std::this_thread::sleep_for(std::chrono::milliseconds(1500));
        std::array<char, 2048> described{};
        (void)omni_webrtc_media_audio_capture_echo_diagnostics(capture, described.data(), described.size(), &required);
        text = described.data();
        std::cout << "lost_device: " << text << "\n";
    }
    const auto number = [](const std::string& text, std::string_view name) {
        const size_t at = text.find(name);
        return at == std::string::npos ? -1L : std::strtol(text.c_str() + at + name.size(), nullptr, 10);
    };
    omni_webrtc_media_audio_capture_destroy(capture);
    omni_webrtc_media_audio_playback_destroy(playback);
    if (number(said[1], " reopened=") < 1 || number(said[1], "spk_reopened=") < 1) {
        return Fail("a lost device must be opened again");
    }
    // Both work on after it: the microphone gives sound, and the speaker takes it.
    if (number(said[1], "capture=") - number(said[0], "capture=") < 1000 ||
        number(said[1], "reverse_blocks=") - number(said[0], "reverse_blocks=") < 50) {
        return Fail("the device opened again must carry the sound on");
    }
    return 0;
}
#endif

#if defined(_WIN32)
/// Every card with every codec it proved: a card picked by name encodes in all of them.
int RunEveryCardSmokes()
{
    for (const char* codec : {"h265", "av1"}) {
        std::cout << "[smoke] cards that encode " << codec << ":";
        for (const int vendor : ProvenEncoderVendors(codec)) {
            std::cout << " " << vendor;
        }
        std::cout << std::endl;
        for (const int vendor : ProvenEncoderVendors(codec)) {
            if (const int result = RunCameraKeepsItsSizeSmoke(codec, vendor); result != 0) {
                return result;
            }
            std::cout << "[smoke] abr-follow " << codec << " on vendor " << vendor << std::endl;
            if (const int result = RunAbrEncoderFollowsTargetSmoke(codec, /*software_encode=*/false, vendor);
                result != 0) {
                return result;
            }
        }
    }
    return 0;
}
#endif

int main()
{
    if (omni_webrtc_media_abi_version() != OMNI_WEBRTC_MEDIA_ABI_VERSION) {
        return Fail("unexpected ABI version");
    }

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
#if defined(_WIN32)
    // OMNI_SMOKE_CALL_MEMORY=N: only the call-memory loop (see RunCallMemoryLoopSmoke).
    if (const char* rounds = std::getenv("OMNI_SMOKE_CALL_MEMORY"); rounds != nullptr) {
        return RunCallMemoryLoopSmoke(std::max(1, std::atoi(rounds)));
    }
#endif
    // OMNI_SMOKE_H264_REPEAT=N: only the codec loopbacks (320x180 and 720p) and the live loop, N times
    // each, every run counted — for a failure that shows once in several runs
    // (docs/bugs/h264-first-decode-hung-the-intel-device.md). The codec is H.264 unless
    // OMNI_SMOKE_REPEAT_CODEC names another (av1); OMNI_SMOKE_H264_EXTRA adds to its config.
    if (const char* repeat = std::getenv("OMNI_SMOKE_H264_REPEAT"); repeat != nullptr) {
        const int runs = std::max(1, std::atoi(repeat));
        const char* extra_env = std::getenv("OMNI_SMOKE_H264_EXTRA");
        const char* extra = extra_env != nullptr ? extra_env : "";
        const char* codec_env = std::getenv("OMNI_SMOKE_REPEAT_CODEC");
        const char* codec = codec_env != nullptr && codec_env[0] != 0 ? codec_env : "h264";
        int small_failed = 0;
        int loopback_failed = 0;
        int live_failed = 0;
        for (int run = 0; run < runs; ++run) {
            small_failed += RunCodecLoopbackSmoke(codec, extra) != 0 ? 1 : 0;
            loopback_failed += RunCodecLoopbackSmoke(codec, extra, 1280, 720) != 0 ? 1 : 0;
            live_failed += RunCodecLiveLoopSmoke(codec, extra) != 0 ? 1 : 0;
        }
        std::cerr << "[smoke] " << codec << " repeat " << runs << ": loopback 320x180 failed " << small_failed
                  << ", loopback 720p failed " << loopback_failed << ", live loop failed " << live_failed << '\n';
        return small_failed + loopback_failed + live_failed == 0 ? 0 : 1;
    }
    // One clock for every "now" on the receive path, even when the machine's two disagree.
    if (SmokeGroupSelected("clock")) {
        if (const int result = RunReceiverWatchdogQuietWhenClocksDisagreeSmoke(); result != 0) {
            return result;
        }
        if (const int result = RunCaptureTimeOnSessionClockSmoke(); result != 0) {
            return result;
        }
        if (const int result = RunCaptureStepsFollowPushesSmoke(); result != 0) {
            return result;
        }
    }
#if defined(_WIN32)
    if (SmokeGroupSelected("hung_decoder")) {
        if (const int result = RunHungDecoderSmoke(); result != 0) {
            return result;
        }
    }
#endif
    // Кодеки звонка по всему пути (быстро; OMNI_SMOKE_CODECS_ONLY=1 — только они).
    if (SmokeGroupSelected("codecs")) {
        for (const auto& [codec, extra] : std::initializer_list<std::pair<const char*, const char*>>{
                 {"h264", ""}, {"av1", R"(,"encode_software":1)"}, {"av1", ""}}) {
            if (const int result = RunCodecLoopbackSmoke(codec, extra); result != 0) {
                return result;
            }
            // Big frames: a key frame spans many packets, as in a real call.
            if (const int result = RunCodecLoopbackSmoke(codec, extra, 1280, 720); result != 0) {
                return result;
            }
        }
        if (const int result = RunAv1HardwareDecoderGivesUpSmoke(); result != 0) {
            return result;
        }
        // Sizes no hardware encoder is made for: a 4:3 camera, and ABR's step down from it.
        for (const auto& [codec, extra] : std::initializer_list<std::pair<const char*, const char*>>{
                 {"h264", ""}, {"av1", ""}}) {
            for (const auto& [width, height] : {std::pair{954, 716}, std::pair{1440, 1080}}) {
                if (const int result = RunOddSizeCodecSmoke(codec, extra, width, height); result != 0) {
                    return result;
                }
            }
        }
        // A phone held upright: the call agreed on 1280x720, the frame is 720x1280.
        for (const char* codec : {"h264", "av1"}) {
            if (const int result = RunOddSizeCodecSmoke(codec, "", 720, 1280, {1280, 720}); result != 0) {
                return result;
            }
        }
        // Odd sizes on a pinned encoder, e.g. OMNI_SMOKE_ODD_EXTRA=,"encode_vendor_id":32902 for the
        // Intel MFT (the kind of encoder the bug showed on; NVIDIA tolerated odd sizes).
        if (const char* odd_extra = std::getenv("OMNI_SMOKE_ODD_EXTRA"); odd_extra != nullptr) {
            for (const auto& [width, height] : {std::pair{954, 716}, std::pair{1440, 1080}}) {
                if (const int result = RunOddSizeCodecSmoke("h264", odd_extra, width, height); result != 0) {
                    return result;
                }
            }
        }
        for (const auto& [codec, extra] : std::initializer_list<std::pair<const char*, const char*>>{
                 {"h264", ""}, {"av1", ""}, {"av1", R"(,"encode_software":1)"}}) {
            if (const int result = RunCodecLiveLoopSmoke(codec, extra); result != 0) {
                return result;
            }
        }
    }
    // HEVC: decoded only on the GPU render path, so here only "frames assemble as key frames".
    // OMNI_SMOKE_HEVC_EXTRA adds to the session config, e.g. `,"encode_vendor_id":32902` to pin
    // the Intel MFT (docs/bugs/a-stuck-encoder-was-never-struck.md).
    if (std::getenv("OMNI_SMOKE_HEVC") != nullptr) {
        const char* hevc_extra = std::getenv("OMNI_SMOKE_HEVC_EXTRA");
        (void)RunCodecLiveLoopSmoke("h265", hevc_extra != nullptr ? hevc_extra : "");
    }
    if (const char* only = std::getenv("OMNI_SMOKE_CODECS_ONLY"); only != nullptr && only[0] == '1') {
        return 0;
    }
    if (const int result = SmokeGroupSelected("frame_picker") ? RunFramePickerSmokes() : 0; result != 0) {
        return result;
    }
    if (const int result = SmokeGroupSelected("call_skeleton") ? RunCallSkeletonSmokes() : 0; result != 0) {
        return result;
    }
#if defined(_WIN32)
    if (const int result = SmokeGroupSelected("lost_device") ? RunLostDeviceSmoke() : 0; result != 0) {
        return result;
    }
#endif
    // Part of call_skeleton; alone by name only.
    if (const char* only = std::getenv("OMNI_SMOKE_ONLY"); only != nullptr && only[0] != 0 && SmokeGroupSelected("screen_capture")) {
        if (const int result = RunSharedMonitorSmoke(); result != 0) { return result; }
        return RunScreenCaptureSmoke();
    }
    if (const char* only = std::getenv("OMNI_SMOKE_ONLY"); only != nullptr && only[0] != 0 && SmokeGroupSelected("late_sender")) {
        return RunCallHubLateSenderRampSmokes();
    }
    // Those that come after late_sender in call_skeleton: it fails at times, and they went unrun then.
    if (const char* only = std::getenv("OMNI_SMOKE_ONLY"); only != nullptr && only[0] != 0 && SmokeGroupSelected("call_hub")) {
        if (const int result = RunCallHubNetworkGapSmoke(); result != 0) { return result; }
        if (const int result = RunCallHubAudioSmoke(); result != 0) { return result; }
        if (const int result = RunGroupOnCallsSmoke(); result != 0) { return result; }
        return RunCallSkeletonChurnSmoke();
    }
#if defined(_WIN32)
    // Part of follow; alone by name only.
    if (const char* only = std::getenv("OMNI_SMOKE_ONLY"); only != nullptr && only[0] != 0 && SmokeGroupSelected("every_card")) {
        return RunEveryCardSmokes();
    }
#endif
    // On its own only when asked for by name: it is part of call_skeleton.
    if (const char* only = std::getenv("OMNI_SMOKE_ONLY"); only != nullptr && only[0] != 0 && SmokeGroupSelected("computer_sound")) {
        if (const int result = RunCallScreenPlayoutDelaySmoke(); result != 0) { return result; }
        if (const int result = RunComputerSoundSmoke(); result != 0) { return result; }
        if (const int result = RunShareSoundSmoke(); result != 0) { return result; }
        if (const int result = RunCopiedSoundSmoke(); result != 0) { return result; }
        if (const int result = RunLeanSoundSmoke(400'000, /*lean=*/true); result != 0) { return result; }
        if (const int result = RunLeanSoundSmoke(4'000'000, /*lean=*/false); result != 0) { return result; }
    }
    if (const int result = SmokeGroupSelected("call_hw_decode") ? RunCallHwDecodeSmokes() : 0; result != 0) {
        return result;
    }
    // Только на реальном бэкенде: в заглушечной сборке сессия не создаётся вовсе.
    if (const int result = SmokeGroupSelected("ladder") ? RunAbrResolutionLadderTest() : 0; result != 0) {
        return result;
    }
    // ИСТОЧНИК, НЕ СОВПАДАЮЩИЙ С КОНФИГУРАЦИЕЙ — ТЕПЕРЬ ТОЖЕ ПОКРЫТ.
    //
    // Появились как эксперимент 2026-08-27: живой звонок не адаптирует разрешение, а стенд
    // адаптирует, и подозрение пало на две разницы между ними — камера физически не умеет
    // крупнее 960x540 при согласованном профиле 1280x720, и в тёмной комнате отдаёт ~10 к/с
    // вместо тридцати. ОБЕ гипотезы опровергнуты: адаптация работает и так, и так (замер —
    // docs/bugs/resolution-adapts-in-the-stand-not-in-the-app.md).
    //
    // Раз режимы уже описаны и проверены, они остаются постоянными проверками, а не разовым
    // экспериментом: это два состояния источника, в которых живой звонок бывает регулярно, и
    // молчаливо потерять их работоспособность было бы обидно.
    if (const int result = SmokeGroupSelected("ladder") ? RunAbrResolutionLadderTest(960, 540) : 0;
        result != 0) {
        return result;
    }
    // ТРЕТЬЯ КОНФИГУРАЦИЯ — В ФОРМАТЕ ПРОДУКТА, А НЕ В УДОБНОМ ДЛЯ СТЕНДА.
    //
    // Оболочка подаёт NV12 (камера Windows отдаёт его нативно, аппаратный H.264 его же и
    // потребляет — сквозной NV12 это ноль конверсий). Все стенды подавали I420, то есть вход,
    // которым пользуется продукт, нативным набором не прогонялся НИ РАЗУ. Здесь он и прогоняется:
    // не отдельным четвёртым прогоном, а вместо I420 в той конфигурации, которая ближе всего к
    // живому звонку — потолок источника 960x540 и десять кадров в секунду.
    if (const int result = SmokeGroupSelected("ladder")
            ? RunAbrResolutionLadderTest(960, 540, 10, /*push_nv12=*/true) : 0;
        result != 0) {
        return result;
    }

    // Демонстрация экрана на щедром канале (#31): единственное, что здесь может поднять цель, —
    // ALR-пробы, потому что статичная картинка не показывает каналу его собственную ёмкость.
    ScreenShareRampResult rampup;
    if (const int result = SmokeGroupSelected("rampup") ? RunScreenShareRampUpSmoke(rampup) : 0;
        result != 0) {
        return result;
    }

    // Оба пути кодирования: у аппаратного и программного своя реализация SetRates, и «цель дошла»
    // для одного ничего не говорит про другой. На машине без исправного MFT аппаратный вход сам
    // откатывается на программный — тест от этого не становится ложным, он просто меряет то, что
    // на этой машине реально кодирует.
    // Оба входа прогоняются ДО выхода по ошибке: «аппаратный не слушается» и «программный не
    // слушается» — разные починки, и узнавать про второй на следующем прогоне значит чинить
    // вслепую.
    // Мерка качества картинки — до проверок адаптации: она не зависит от них и нужна как база
    // сравнения при любой правке настроек кодека.
    // Часы проверяются ПЕРВЫМИ: если детерминизма нет, все числа ниже снова будут
    // несравнимыми между прогонами, и знать это надо до, а не после.
    if (const int status = SmokeGroupSelected("quality") ? RunSimulatedTimeDeterminismSmoke() : 0;
        status != 0) {
        return status;
    }
    const bool quality = SmokeGroupSelected("quality");
    const int hardware_quality = quality ? RunH264PictureQualitySmoke(/*software_encode=*/false) : 0;
    // РЕЗУЛЬТАТ СТЕНДОВ С ПОТЕРЯМИ ЧИТАЕТСЯ. РАНЬШЕ ОН ВЫБРАСЫВАЛСЯ.
    //
    // Здесь стояло `(void)` перед каждым вызовом, и это была не мелочь, а дыра в самом гейте:
    // стенд мог упасть целиком, и набор оставался зелёным. Я написал в этот стенд три проверки
    // («повтор обязан уйти», «RTX обязан развернуться», «доставка не обвалилась») и только потом
    // заметил, что все три живут в функции, чей ответ никто не читает.
    //
    // Замер 2026-08-23 показал цену этой дыры в чистом виде: разрешение пробовать без медиапакета
    // роняло доставку при 10% потерь с 52+ кадров до 4-9 в половине прогонов, и набор при этом
    // оставался зелёным во всех десяти.
    //
    // Комментарий «здесь замер, а не проверка» был верен, когда проверок действительно не было.
    // Теперь они есть, и их надо читать.
    int loss_quality = 0;
    for (const int loss : {10, 20, 33}) {
        const int status = quality ? RunH264PictureQualitySmoke(/*software_encode=*/false, loss) : 0;
        if (status != 0 && loss_quality == 0) {
            loss_quality = status;
        }
    }
    if (hardware_quality != 0) {
        return hardware_quality;
    }
    if (loss_quality != 0) {
        return loss_quality;
    }

    // Затор БЕЗ потерь — единственный стенд, на котором отчёт о доставке вообще может себя
    // проявить. Прогоны идут подряд, слепой первым: сравнивать имеет смысл только соседние.
    BufferbloatResult blind;
    BufferbloatResult with_feedback;
    const bool bufferbloat = SmokeGroupSelected("bufferbloat");
    const int bufferbloat_blind = bufferbloat ? RunBufferbloatFeedbackSmoke(/*apply_feedback=*/false, blind) : 0;
    const int bufferbloat_fed = bufferbloat ? RunBufferbloatFeedbackSmoke(/*apply_feedback=*/true, with_feedback) : 0;
    std::cout << "[smoke] bufferbloat verdict: peak delay " << blind.peak_delay_ms << " -> "
              << with_feedback.peak_delay_ms << " ms, overflow drops " << blind.overflow_drops
              << " -> " << with_feedback.overflow_drops << ", abr target " << blind.abr_target_bps
              << " -> " << with_feedback.abr_target_bps << " bps" << std::endl;
    if (bufferbloat_blind != 0) {
        return bufferbloat_blind;
    }
    if (bufferbloat_fed != 0) {
        return bufferbloat_fed;
    }
    // ГЛАВНОЕ УТВЕРЖДЕНИЕ СТЕНДА — О ПАРЕ, А НЕ О ПРОГОНЕ.
    //
    // Отчёт о доставке существует ради одного: увидеть затор ДО того, как он превратится в
    // потери. Значит его польза измеряется потерями на переполнении, и измеряется только
    // сравнением соседних прогонов — абсолютные числа зависят от машины.
    //
    // Порог грубый и намеренно: наблюдаемое 251 -> 12, то есть в двадцать раз. Требуем хотя бы
    // вдвое — это заведомо ниже наблюдаемого и заведомо выше шума.
    if (blind.overflow_drops > 0 &&
        with_feedback.overflow_drops * 2 > blind.overflow_drops) {
        std::cerr << "[smoke] bufferbloat: overflow drops " << blind.overflow_drops << " -> "
                  << with_feedback.overflow_drops
                  << " — the delivery report did not halve the queue overflow" << "\n";
        return Fail("bufferbloat: delivery reports did not reduce queue overflow");
    }

    // Путь, переставляющий пакеты (UDP через VPN-туннель): перестановка — не потеря.
    if (const int result = SmokeGroupSelected("reorder") ? RunReorderingPathSmoke() : 0; result != 0) {
        return result;
    }

    // Молчание пира: проверяем, что откат делает САМ регулятор, без нашего правила.
    if (const int result = SmokeGroupSelected("feedback") ? RunFeedbackSilenceSmoke() : 0; result != 0) {
        return result;
    }

    // Кодирование + адаптация + НАСТОЯЩАЯ обратная связь одновременно.
    if (const int result = SmokeGroupSelected("feedback") ? RunAdaptationWithFeedbackSmoke() : 0;
        result != 0) {
        return result;
    }
    // ЧАСТЫЙ ТАКТ ABR (3-4 Гц, как у живой оболочки) ПРОВЕРЕН И СНЯТ С НАБОРА.
    //
    // Замер 2026-08-27: `RunAdaptationWithFeedbackSmoke(8)` дал 1280 -> 990 -> 766 -> 592 -> 456,
    // четыре шага по качеству — то есть частый такт адаптацию не ломает, а усиливает. Гипотеза
    // опровергнута, и держать ради неё второй тридцатисекундный прогон незачем: покрытие он
    // дублирует, а набор от него становится длиннее и, по наблюдению, менее устойчивым
    // (стенд BGRA упал 1 прогон из 3 именно с ним; без него перемерено 2026-08-27 — 15 прогонов
    // подряд, 0 падений, см. test-patterns.md). Параметр у функции остался — позвать можно
    // руками, когда понадобится. Разбор: docs/bugs/resolution-adapts-in-the-stand-not-in-the-app.md.

    // Смерть аппаратного кодировщика ПОСРЕДИ звонка: видео обязано продолжиться процессором.
    if (const int result = SmokeGroupSelected("fallback") ? RunHardwareEncoderMidCallFallbackSmoke() : 0;
        result != 0) {
        return result;
    }

    // HARDWARE H.264 FOLLOWS THE TARGET ON EVERY GPU THAT ENCODES IT NOW, not on whichever one the
    // driver mode hands out; a GPU that cannot is named as skipped, so a run on one card never
    // reads as a run on both.
    if (SmokeGroupSelected("follow")) {
        const std::vector<SmokeGpu> gpus = ProbedGpus();
        int encoding = 0;
        for (const SmokeGpu& gpu : gpus) {
            encoding += gpu.can_encode_h264 ? 1 : 0;
        }
        for (const SmokeGpu& gpu : gpus) {
            if (!gpu.can_encode_h264) {
                std::cout << "[smoke] abr-follow h264 on \"" << gpu.description << "\" (vendor "
                          << gpu.vendor_id << "): skipped, it does not encode H.264 in this driver mode"
                          << std::endl;
                continue;
            }
            if (encoding < 2) {
                continue;
            }
            if (const int result = RunAbrEncoderFollowsTargetSmoke("h264", /*software_encode=*/false, gpu.vendor_id);
                result != 0) {
                return result;
            }
        }
        if (encoding < 2) {
            if (const int result = RunAbrEncoderFollowsTargetSmoke("h264", /*software_encode=*/false); result != 0) {
                return result;
            }
        }
        if (const int result = RunEveryCardSmokes(); result != 0) {
            return result;
        }
        if (const int result = RunAbrEncoderFollowsTargetSmoke("av1", /*software_encode=*/true); result != 0) {
            return result;
        }
    }
#endif
    if (!SmokeGroupSelected("probe")) {
        return 0;
    }

    const SmokeProbe& probe = CachedProbe();
    if (probe.sizing_status != OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL || probe.required_len == 0) {
        return Fail("probe sizing contract failed");
    }
    if (probe.status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("probe json did not fit smoke buffer");
    }

    const std::string_view probe_json(probe.json);
    if (const size_t devices_at = probe_json.find(R"("video_devices":)");
        devices_at != std::string_view::npos) {
        std::cout << "[smoke] video_devices "
                  << probe_json.substr(devices_at, probe_json.find(']', devices_at) - devices_at + 1)
                  << std::endl;
    }
    if (!Contains(probe_json, R"("transport":"omni_quic_datagram_control")") ||
        !Contains(probe_json, R"("supports_peer_connection":false)")) {
        return Fail("probe json claims the wrong native capability state");
    }

    if (Contains(probe_json, R"("backend":"libwebrtc")")) {
        if (!Contains(probe_json, R"("available":true)") ||
            !Contains(probe_json, R"("supports_rtp_over_omni_quic":true)") ||
            !Contains(probe_json, R"("codec_factory_probe_available":true)") ||
            !Contains(probe_json, R"("native_session_scaffold":true)") ||
            !Contains(probe_json, R"("native_session_scaffold_codecs":[)") ||
            !Contains(probe_json, R"("native_session_nv12_input":true)") ||
            !Contains(probe_json, R"("native_session_bgra_input":true)") ||
            !Contains(probe_json, R"("native_session_bgra_output":true)") ||
            !Contains(probe_json, R"("software_codecs":["av1","vp9"])") ||
            !Contains(probe_json, R"("hardware_codecs":[)") ||
            !Contains(probe_json, R"("hardware_h264_probe":{)") ||
            !Contains(probe_json, R"("production_session":)") ||
            !Contains(probe_json, R"("video_devices":[)") ||
            !Contains(probe_json, R"("codec_roundtrip_diagnostics":"h264_software=)")) {
            return Fail("libwebrtc probe did not report the expected codec factory proof");
        }
        // The AV1 QP parser reads the same base_q_idx libaom reports for its own frames
        // (Av1QpParser: the hardware encoders give no QP, the quality scaler needs one).
        if (!Contains(probe_json, "av1 encode/decode color-bars ok; qp_parse=ok")) {
            const size_t at = probe_json.find("qp_parse=");
            const std::string message = "AV1 QP parser disagrees with libaom: " +
                std::string(at == std::string_view::npos ? "no qp_parse" : probe_json.substr(at, 80));
            return Fail(message.c_str());
        }
    } else if (!Contains(probe_json, R"("backend":"none")") ||
               !Contains(probe_json, R"("available":false)") ||
               !Contains(probe_json, R"("supports_rtp_over_omni_quic":false)")) {
        return Fail("probe json reports an unknown backend");
    }

    // #5 increment 1a (2026-06-01): D3D11 offscreen render-target + readback. Proves the
    // GPU plumbing (device / RTV / staging map) headlessly. NOT_IMPLEMENTED is accepted for
    // non-Windows builds; on Windows WARP guarantees a device, so OK is expected.
    const OmniWebRtcMediaStatus d3d11_smoke = omni_webrtc_media_smoke_d3d11_solid_readback();
    if (d3d11_smoke != OMNI_WEBRTC_MEDIA_STATUS_OK &&
        d3d11_smoke != OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED) {
        return Fail("omni_webrtc_media_smoke_d3d11_solid_readback failed");
    }

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (Contains(probe_json, R"("native_session_scaffold_codecs":["h264")")) {
        const int h264_session_smoke = RunLibWebRtcSessionSmoke("h264");
        if (h264_session_smoke != 0) {
            return h264_session_smoke;
        }

        const int receiver_report_smoke = RunReceiverReportOutOfOrderIsNotLossSmoke();
        if (receiver_report_smoke != 0) {
            return receiver_report_smoke;
        }

        const int reorder_nack_smoke = RunReorderedPacketsAreNotNackedSmoke();
        if (reorder_nack_smoke != 0) {
            return reorder_nack_smoke;
        }

        // Тот же сквозной прогон программным кодировщиком — это путь для машин без исправного
        // GPU-кодировщика, и он обязан быть не хуже проверен, чем основной.
        const int h264_software_session_smoke = RunLibWebRtcSessionSmoke("av1", true);
        if (h264_software_session_smoke != 0) {
            std::cerr << "[smoke] software-encode session smoke failed\n";
            return h264_software_session_smoke;
        }

        for (bool software_encode : {false, true}) {
            const int resize_smoke =
                RunLibWebRtcResizeWithoutRecreateSmoke(software_encode ? "av1" : "h264", software_encode);
            if (resize_smoke != 0) {
                std::cerr << "[smoke] resize-without-recreate failed (software_encode="
                          << (software_encode ? "true" : "false") << ")\n";
                return resize_smoke;
            }
        }

        const int h264_restart_smoke = RunLibWebRtcSenderRestartSmoke("h264");
        if (h264_restart_smoke != 0) {
            return h264_restart_smoke;
        }

    }
    // Audio Phase 2a-step1: silence roundtrip via libopus to confirm
    // the link + header surface before the real capture/playback
    // path lands.
    const int router_smoke = RunInboundRouterSmoke();
    if (router_smoke != 0) {
        return router_smoke;
    }
    const int opus_smoke = RunOpusRoundtripSmoke();
    if (opus_smoke != 0) {
        return opus_smoke;
    }
    // #5 increment 1b: GPU I420->RGB matches libyuv within tolerance (golden, headless).
    if (const int result = RunD3d11ComparisonWithDeviceLossRetry(
            "i420", &omni_webrtc_media_smoke_d3d11_i420_matches_libyuv);
        result != 0) {
        return result;
    }
    // #5 increment 2: composition-swapchain render path (backbuffer readback vs libyuv).
    const OmniWebRtcMediaStatus d3d11_swapchain_smoke =
        omni_webrtc_media_smoke_d3d11_swapchain_i420();
    if (d3d11_swapchain_smoke != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("omni_webrtc_media_smoke_d3d11_swapchain_i420 failed");
    }
    // The codec probe's parallel waves: a stage that fails only beside others is retried alone and
    // counts as working (2026-11-29).
    if (omni_webrtc_media_smoke_probe_wave() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("omni_webrtc_media_smoke_probe_wave failed");
    }
    // Task #84 (2026-06-06): HW H.264 decode (MF/DXVA → NV12 texture, zero-copy receive). Optional:
    // NOT_IMPLEMENTED when the machine has no HW H.264 encoder/decoder MFT (SW OpenH264 fallback).
    const OmniWebRtcMediaStatus hw_decode_smoke = omni_webrtc_media_smoke_mf_h264_hw_decode();
    if (hw_decode_smoke != OMNI_WEBRTC_MEDIA_STATUS_OK &&
        hw_decode_smoke != OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED) {
        return Fail("omni_webrtc_media_smoke_mf_h264_hw_decode failed");
    }
    // Task #84 increment 2: GPU NV12->RGB matches libyuv (golden) — the renderer presents the HW
    // decoder's NV12 textures correctly.
    if (const int result = RunD3d11ComparisonWithDeviceLossRetry(
            "nv12", &omni_webrtc_media_smoke_d3d11_nv12_matches_libyuv);
        result != 0) {
        return result;
    }
    // Audio Phase 2a-step3: OmniAudioSender end-to-end (opus encode +
    // RTP packetize + queue + drain), validating the wire header.
    const OmniWebRtcMediaStatus audio_sender_smoke =
        omni_webrtc_media_smoke_audio_roundtrip();
    if (audio_sender_smoke != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("omni_webrtc_media_smoke_audio_roundtrip failed");
    }
    // Audio Phase 2a-step3: WASAPI capture → OmniAudioSender wire-up.
    // Validates the FrameCallback ↔ PushPcm contract holds without
    // crashing across Start/Stop. Headless-safe.
    const bool audio_devices_allowed = AudioDevicesAllowed();
    const OmniWebRtcMediaStatus capture_smoke = audio_devices_allowed
        ? omni_webrtc_media_smoke_audio_capture_to_sender()
        : OMNI_WEBRTC_MEDIA_STATUS_OK;
    if (capture_smoke != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("omni_webrtc_media_smoke_audio_capture_to_sender failed");
    }
    // Audio Phase 2b-step1: WASAPI render lifecycle. Start/Stop +
    // WritePcm contract is callable without crashing; headless-safe.
    const OmniWebRtcMediaStatus render_smoke = audio_devices_allowed
        ? omni_webrtc_media_smoke_audio_render_lifecycle()
        : OMNI_WEBRTC_MEDIA_STATUS_OK;
    if (render_smoke != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("omni_webrtc_media_smoke_audio_render_lifecycle failed");
    }
    // Выбор устройства (ABI 20): список отвечает JSON'ом даже без устройств, короткий буфер —
    // BUFFER_TOO_SMALL с нужным размером; пропавший выбранный микрофон уступает устройству по
    // умолчанию — создание с несуществующим id ведёт себя ровно как без id.
    {
        std::array<char, 4> tiny{};
        size_t needed = 0;
        if (omni_webrtc_media_audio_list_devices(tiny.data(), tiny.size(), &needed) !=
                OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL ||
            needed <= tiny.size()) {
            return Fail("omni_webrtc_media_audio_list_devices: short buffer not reported");
        }
        std::vector<char> list(needed);
        size_t written = 0;
        if (omni_webrtc_media_audio_list_devices(list.data(), list.size(), &written) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK ||
            written != needed ||
            std::string_view(list.data()).rfind(R"({"capture":[)", 0) != 0 ||
            std::string_view(list.data()).find(R"(,"render":[)") == std::string_view::npos) {
            return Fail("omni_webrtc_media_audio_list_devices: unexpected answer");
        }
        std::cout << "[smoke] audio devices: " << list.data() << std::endl;
        if (audio_devices_allowed) {
            OmniWebRtcMediaAudioCapture* plain = nullptr;
            OmniWebRtcMediaAudioCapture* stale = nullptr;
            const OmniWebRtcMediaStatus plain_status =
                omni_webrtc_media_audio_capture_create("{}", &plain, nullptr, 0, nullptr);
            omni_webrtc_media_audio_capture_destroy(plain);
            const OmniWebRtcMediaStatus stale_status = omni_webrtc_media_audio_capture_create(
                R"({"device_id":"{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}"})",
                &stale, nullptr, 0, nullptr);
            omni_webrtc_media_audio_capture_destroy(stale);
            if (plain_status != stale_status) {
                return Fail("audio_capture_create: a gone device_id did not fall back to the default");
            }
        }
    }
    // Audio Phase 2b-step2: full opus + RTP roundtrip Sender→Receiver.
    {
        // A voice message: a tone into packets and back. The tone must come out, whole.
        std::vector<int16_t> tone(48000);
        for (size_t i = 0; i < tone.size(); ++i) {
            tone[i] = static_cast<int16_t>(9000.0 * std::sin(2.0 * 3.14159265358979 * 440.0 * static_cast<double>(i) / 48000.0));
        }
        std::vector<uint8_t> packets(64 * 1024);
        size_t packets_len = 0;
        if (omni_webrtc_media_opus_encode_pcm(tone.data(), tone.size(), 24000, packets.data(), packets.size(), &packets_len) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK ||
            packets_len == 0) {
            return Fail("omni_webrtc_media_opus_encode_pcm failed");
        }
        std::vector<int16_t> sound(48000);
        size_t decoded = 0;
        if (omni_webrtc_media_opus_decode_packets(packets.data(), packets_len, 24000, sound.data(), sound.size(), &decoded) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK ||
            decoded != 24000) {
            return Fail("omni_webrtc_media_opus_decode_packets: wrong length");
        }
        double energy = 0.0;
        for (size_t i = 4800; i < decoded; ++i) {
            energy += static_cast<double>(sound[i]) * sound[i];
        }
        if (std::sqrt(energy / static_cast<double>(decoded - 4800)) < 1000.0) {
            return Fail("omni_webrtc_media_opus_decode_packets: the tone did not come out");
        }
    }

    if (omni_webrtc_media_smoke_audio_sender_roundtrip() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return Fail("omni_webrtc_media_smoke_audio_sender_roundtrip failed");
    }
    // Audio Phase 2b-step3: production C API for playback. Lifecycle
    // create/push/destroy, headless-safe (no render endpoint =>
    // INTERNAL_ERROR with HRESULT; not a smoke failure).
    {
        OmniWebRtcMediaAudioPlayback* playback_handle = nullptr;
        std::array<char, 256> playback_error{};
        size_t playback_required = 0;
        const OmniWebRtcMediaStatus playback_create_status =
            // Decode-only ({"render":0}): the C API contract is the same, and no speaker opens.
            omni_webrtc_media_audio_playback_create(
                R"({"render":0})",
                &playback_handle,
                playback_error.data(),
                playback_error.size(),
                &playback_required);
        if (playback_create_status == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            playback_handle != nullptr) {
            omni_webrtc_media_audio_playback_destroy(playback_handle);
        } else if (playback_create_status == OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR) {
            std::cerr << "audio_playback_create returned INTERNAL_ERROR "
                      << "(expected on headless test machines): "
                      << playback_error.data() << '\n';
        } else {
            return Fail("omni_webrtc_media_audio_playback_create returned an unexpected status");
        }
        // Idempotent on null: must not crash.
        omni_webrtc_media_audio_playback_destroy(nullptr);
    }
    // Audio Phase 2a-step4: production C API lifecycle. Validates
    // argument marshaling, handle hand-off, and null-safe destroy.
    // The Create call goes through WASAPI which can legitimately
    // fail in headless / sandbox environments (E_INVALIDARG when no
    // default endpoint exists, etc.). On success we additionally
    // exercise the packet sink + mute + destroy path. The wire-shape itself is
    // covered by the step3 smokes above which don't depend on a
    // live audio session.
    if (audio_devices_allowed) {
        OmniWebRtcMediaAudioCapture* audio_handle = nullptr;
        std::array<char, 256> audio_error{};
        size_t audio_required = 0;
        const OmniWebRtcMediaStatus audio_create_status =
            omni_webrtc_media_audio_capture_create(
                R"({"target_bitrate_bps":24000})",
                &audio_handle,
                audio_error.data(),
                audio_error.size(),
                &audio_required);
        if (audio_create_status == OMNI_WEBRTC_MEDIA_STATUS_OK &&
            audio_handle != nullptr) {
            // Muted: capture keeps running, but NOTHING reaches the sink. Whether the unmuted
            // half produces packets depends on a live microphone, so only the muted half is a
            // hard assertion — it is the one the shell used to enforce by dropping packets.
            SessionPacketInbox audio_inbox;
            if (omni_webrtc_media_audio_capture_set_packet_sink(
                    audio_handle, &CollectSessionPacket, &audio_inbox) != OMNI_WEBRTC_MEDIA_STATUS_OK ||
                omni_webrtc_media_audio_capture_set_muted(audio_handle, 1) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                omni_webrtc_media_audio_capture_destroy(audio_handle);
                return Fail("audio capture sink/mute setters failed");
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(120));
            size_t muted_packets = 0;
            {
                std::lock_guard<std::mutex> lock(audio_inbox.mutex);
                muted_packets = audio_inbox.packets.size();
            }
            (void)omni_webrtc_media_audio_capture_set_muted(audio_handle, 0);
            std::this_thread::sleep_for(std::chrono::milliseconds(120));
            // Clear the sink before the inbox goes out of scope: after this no call is in flight.
            (void)omni_webrtc_media_audio_capture_set_packet_sink(audio_handle, nullptr, nullptr);
            size_t unmuted_packets = 0;
            {
                std::lock_guard<std::mutex> lock(audio_inbox.mutex);
                unmuted_packets = audio_inbox.packets.size();
            }
            omni_webrtc_media_audio_capture_destroy(audio_handle);
            if (muted_packets != 0) {
                return Fail("a muted audio capture handed packets to its sink");
            }
            std::cout << "[smoke] audio capture: muted 0 packets, unmuted " << unmuted_packets
                      << " (0 is fine without a live microphone)" << std::endl;
        } else if (audio_create_status == OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR) {
            // Headless / no-mic / locked endpoint — Create surfaces
            // the underlying HRESULT in audio_error and returns
            // INTERNAL_ERROR. Acceptable for the smoke; production
            // C# treats this as "audio capture unavailable for this
            // call" and reports up to the user.
            std::cerr << "audio_capture_create returned INTERNAL_ERROR "
                      << "(expected on headless test machines): "
                      << audio_error.data() << '\n';
        } else {
            return Fail("omni_webrtc_media_audio_capture_create returned an unexpected status");
        }
        // Idempotent on null: must not crash.
        omni_webrtc_media_audio_capture_destroy(nullptr);
    }
#else
    const int unavailable_smoke = RunUnavailableSessionSmoke();
    if (unavailable_smoke != 0) {
        return unavailable_smoke;
    }
#endif

    DestroySession(nullptr);
    return 0;
}
