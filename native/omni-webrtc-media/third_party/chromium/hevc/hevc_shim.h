// What the files of this folder used of Chromium's base/, ui/gfx/ and media/base/, reduced to what
// they need (see README.md). Written for Omni; no operating system in it.
#ifndef OMNI_HEVC_SHIM_H_
#define OMNI_HEVC_SHIM_H_

#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <iterator>
#include <limits>
#include <map>
#include <memory>
#include <optional>
#include <span>
#include <type_traits>
#include <utility>
#include <vector>

namespace media {

// The stream comes from another person's machine. Chromium builds with a standard library that ends
// the process on an index past the end; ours does not check. Here such an index, and a failed CHECK,
// gives the first element and leaves a mark: the decoder drops the stream after the step
// (H265Decoder::Decode), nothing is read or written past an array.
inline thread_local bool g_hevc_fault = false;
inline void HevcFault() { g_hevc_fault = true; }
inline bool TakeHevcFault() { return std::exchange(g_hevc_fault, false); }

template <typename T, std::size_t N>
struct CheckedArray : std::array<T, N> {
  using Base = std::array<T, N>;
  constexpr T& operator[](std::size_t i) { return Base::operator[](Index(i)); }
  constexpr const T& operator[](std::size_t i) const { return Base::operator[](Index(i)); }
  bool operator==(const CheckedArray&) const = default;

 private:
  static constexpr std::size_t Index(std::size_t i) {
    if (i < N) {
      return i;
    }
    HevcFault();
    return 0;
  }
};

// Integer arithmetic that remembers an overflow (base::CheckedNumeric<int>).
class CheckedInt {
 public:
  CheckedInt(int64_t value) : value_(value) { Check(); }
  CheckedInt& operator+=(int64_t other) { return Set(value_ + other); }
  CheckedInt& operator-=(int64_t other) { return Set(value_ - other); }
  CheckedInt& operator*=(int64_t other) { return Set(value_ * other); }
  bool IsValid() const { return valid_; }
  int ValueOrDefault(int fallback) const { return valid_ ? static_cast<int>(value_) : fallback; }
  int ValueOrDie() const { return ValueOrDefault(0); }
  bool AssignIfValid(int* out) const {
    if (valid_) {
      *out = static_cast<int>(value_);
    }
    return valid_;
  }

 private:
  // Both sides of every operation fit an int, so int64_t never overflows itself.
  CheckedInt& Set(int64_t value) {
    if (valid_) {
      value_ = value;
      Check();
    }
    return *this;
  }
  void Check() {
    if (value_ < std::numeric_limits<int>::min() || value_ > std::numeric_limits<int>::max()) {
      valid_ = false;
      value_ = 0;
    }
  }
  int64_t value_ = 0;
  bool valid_ = true;
};

// A reference-counted base and its pointer (base::RefCountedThreadSafe, scoped_refptr).
class RefCounted {
 public:
  RefCounted() = default;
  RefCounted(const RefCounted&) = delete;
  RefCounted& operator=(const RefCounted&) = delete;
  void AddRef() const { refs_.fetch_add(1, std::memory_order_relaxed); }
  void Release() const {
    if (refs_.fetch_sub(1, std::memory_order_acq_rel) == 1) {
      delete this;
    }
  }

 protected:
  virtual ~RefCounted() = default;

 private:
  mutable std::atomic<int> refs_{0};
};

template <typename T>
class scoped_refptr {
 public:
  scoped_refptr() = default;
  scoped_refptr(std::nullptr_t) {}
  scoped_refptr(T* ptr) : ptr_(ptr) {
    if (ptr_ != nullptr) {
      ptr_->AddRef();
    }
  }
  scoped_refptr(const scoped_refptr& other) : scoped_refptr(other.ptr_) {}
  scoped_refptr(scoped_refptr&& other) noexcept : ptr_(std::exchange(other.ptr_, nullptr)) {}
  ~scoped_refptr() {
    if (ptr_ != nullptr) {
      ptr_->Release();
    }
  }
  scoped_refptr& operator=(scoped_refptr other) noexcept {
    std::swap(ptr_, other.ptr_);
    return *this;
  }
  T* get() const { return ptr_; }
  T* operator->() const { return ptr_; }
  T& operator*() const { return *ptr_; }
  explicit operator bool() const { return ptr_ != nullptr; }

 private:
  T* ptr_ = nullptr;
};

struct HevcSize {
  int width = 0;
  int height = 0;
  bool operator==(const HevcSize&) const = default;
};

struct HevcRect {
  int x = 0;
  int y = 0;
  int width = 0;
  int height = 0;
  bool operator==(const HevcRect&) const = default;
  bool IsWithin(const HevcSize& size) const {
    return x >= 0 && y >= 0 && width > 0 && height > 0 && x <= size.width - width && y <= size.height - height;
  }
};

// Messages are dropped; their arguments are still compiled.
struct NullLog {
  template <typename T>
  const NullLog& operator<<(const T&) const {
    return *this;
  }
};

}  // namespace media

#define DVLOG(level) \
  if (true) {        \
  } else             \
    ::media::NullLog()
#define CHECK(condition)      \
  do {                        \
    if (!(condition)) {       \
      ::media::HevcFault();   \
    }                         \
  } while (0)
#define DCHECK(condition) CHECK(condition)

#endif  // OMNI_HEVC_SHIM_H_
