#include <algorithm>
#include <cstdlib>
#include <functional>
#include <iostream>
#include <map>
#include <memory>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

namespace shapes {
volatile int *nothing;
struct Base { virtual ~Base() = default; virtual int area(int x) const = 0; };
template <typename T, int N> struct Square : Base {
    int area(int x) const override { return helper(T(x)); }
    __attribute__((noinline)) int helper(T x) const { return *nothing + int(x) * N; }
};
}
struct Dies { ~Dies() noexcept { throw std::runtime_error("in a destructor"); } };
static __attribute__((noinline)) int through_lambda(const std::function<int(int)> &f) { return f(3) + 1; }
int operator+(const std::string &, shapes::Base &b) { return b.area(5); }

int main(int argc, char **argv) {
    std::string how = argc > 1 ? argv[1] : "virtual";
    std::unique_ptr<shapes::Base> b = std::make_unique<shapes::Square<long, 7>>();
    if (how == "virtual") return through_lambda([&](int x) { return how + *b + x; });
    if (how == "throw") { std::vector<int> v(3); return through_lambda([&](int x) { return v.at(x + 10); }); }
    if (how == "destructor") { Dies d; }
    if (how == "sort") { std::vector<std::string> v{"b", "a", "c"}; std::sort(v.begin(), v.end(), [&](auto &x, auto &y) { return x + *b < 3; }); }
    if (how == "thread") { std::thread t([&] { through_lambda([&](int x) { return *shapes::nothing + x; }); }); t.join(); }
    return 1;
}
