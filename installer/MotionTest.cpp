// The hosted Windows runner may have only a software adapter. Never ship that path.
#include "Transfer.cpp"
#include <cstdio>

int main() {
    HMODULE dll = LoadLibraryW(L"VoxFlowMotion.dll");
    if (!dll || !GetProcAddress(dll, "StartMotion") || !GetProcAddress(dll, "MoveFileIcon")
        || !GetProcAddress(dll, "StopMotion")) return 1;
    if (FAILED(CoInitialize(nullptr))) return 2;
    HWND page = CreateWindowW(L"STATIC", L"Transfer test", WS_POPUP, 0, 0, 600, 320,
                              nullptr, nullptr, nullptr, nullptr);
    if (!page) return 3;
    Motion test{};
    auto create = [&](D3D_DRIVER_TYPE driver) {
        return test.init(page, L"assets\\document.png", L"assets\\progress-grad.bmp",
                         {160, 130, 190, 178}, {40, 80, 560, 98}, 178, driver);
    };
    HRESULT hr = create(D3D_DRIVER_TYPE_HARDWARE);
    if (hr == DXGI_ERROR_UNSUPPORTED) {
        puts("No hardware adapter. Checking DirectComposition API with WARP in test only.");
        hr = create(D3D_DRIVER_TYPE_WARP);
    }
    if (FAILED(hr)) { printf("DirectComposition init failed: %08lx\n", hr); return 4; }
    for (int percent : {0, 1, 25, 25, 53, 99, 100}) {
        if (FAILED(test.update(percent / 100.0))) return 5;
        if (test.start > test.goal || test.goal != percent / 100.0) return 6;
    }
    if (FAILED(test.device->WaitForCommitCompletion())) return 7;
    puts("DirectComposition attach, progress and completion passed.");
    return 0;
}
