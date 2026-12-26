// The job server asks a loaded plugin what it contains and gets the answer in a buffer that it
// frees itself. This checks that the buffer holds the whole answer and that nothing is written
// past its end, which would damage the memory next to it.
//
// Build and run with scripts/test-scheduler.sh.
#include "../common/scheduler.cpp"
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <new>
#include <string>

// Every array gets a few known bytes after its end.
static constexpr size_t GUARD = 16;
static constexpr unsigned char MARK = 0xA5;

void *operator new[](size_t size) {
    auto p = static_cast<unsigned char*>(malloc(size + GUARD));
    if (!p) throw std::bad_alloc();
    memset(p + size, MARK, GUARD);
    return p;
}
void operator delete[](void *p) noexcept { free(p); }
void operator delete[](void *p, size_t) noexcept { free(p); }

int main() {
    for (size_t length = 1; length <= 64; length++) {
        const std::string name(length, 'x');
        Plugin plugin;
        plugin.contents.add(__contents::machine(name.c_str()));
        char *json = nullptr;
        size_t size = 0;
        plugin_contents(&plugin, &json, &size);
        if (std::string(json, size) != plugin.contents.to_json()) {
            printf("FAIL contents: the answer for a name of %zu letters is not the plugin's\n", length);
            return 1;
        }
        for (size_t i = 0; i < GUARD; i++) {
            if (static_cast<unsigned char>(json[size + i]) != MARK) {
                printf("FAIL contents: byte %zu past the end of a buffer of %zu bytes was overwritten\n", i + 1, size);
                return 1;
            }
        }
        delete[] json;
    }
    printf("ok   contents: written within their buffer\n");
}
