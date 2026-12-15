// The installer is 32-bit even when the application it installs is x64.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11.h>
#include <dcomp.h>
#include <dcompanimation.h>
#include <wincodec.h>
#include <wrl/client.h>
#include <algorithm>
#include <memory>

using Microsoft::WRL::ComPtr;
#define CHECK(call) do { const HRESULT hr_ = (call); if (FAILED(hr_)) return hr_; } while (0)

namespace {
struct Motion {
    ComPtr<IDCompositionDevice> device;
    ComPtr<IDCompositionTarget> target;
    ComPtr<IDCompositionVisual> file;
    ComPtr<IDCompositionRectangleClip> clip;
    float origin, distance, width;
    double start = 0, goal = 0, duration = 0;
    LARGE_INTEGER frequency{}, stamp{};

    HRESULT image(IWICImagingFactory* factory, ID3D11DeviceContext* context,
                  const wchar_t* path, int w, int h, IDCompositionVisual* visual) {
        if (w <= 0 || h <= 0 || w > 16384 || h > 1024) return E_INVALIDARG;
        ComPtr<IWICBitmapDecoder> decoder;
        ComPtr<IWICBitmapFrameDecode> frame;
        ComPtr<IWICBitmapScaler> scaler;
        ComPtr<IWICFormatConverter> pixels;
        CHECK(factory->CreateDecoderFromFilename(path, nullptr, GENERIC_READ,
              WICDecodeMetadataCacheOnLoad, &decoder));
        CHECK(decoder->GetFrame(0, &frame));
        CHECK(factory->CreateBitmapScaler(&scaler));
        CHECK(scaler->Initialize(frame.Get(), w, h, WICBitmapInterpolationModeFant));
        CHECK(factory->CreateFormatConverter(&pixels));
        CHECK(pixels->Initialize(scaler.Get(), GUID_WICPixelFormat32bppPBGRA,
              WICBitmapDitherTypeNone, nullptr, 0, WICBitmapPaletteTypeCustom));
        std::unique_ptr<BYTE[]> data(new (std::nothrow) BYTE[w*h*4]);
        if (!data) return E_OUTOFMEMORY;
        CHECK(pixels->CopyPixels(nullptr, w*4, w*h*4, data.get()));

        ComPtr<IDCompositionSurface> surface;
        CHECK(device->CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM,
              DXGI_ALPHA_MODE_PREMULTIPLIED, &surface));
        POINT offset{};
        ComPtr<IDXGISurface> buffer;
        CHECK(surface->BeginDraw(nullptr, IID_PPV_ARGS(&buffer), &offset));
        ComPtr<ID3D11Texture2D> texture;
        HRESULT result = buffer.As(&texture);
        if (SUCCEEDED(result)) {
            UINT x = offset.x, y = offset.y;
            D3D11_BOX box{x, y, 0, x + w, y + h, 1};
            context->UpdateSubresource(texture.Get(), 0, &box, data.get(), w*4, 0);
        }
        CHECK(surface->EndDraw());
        CHECK(result);
        return visual->SetContent(surface.Get());
    }

    HRESULT init(HWND page, const wchar_t* document, const wchar_t* gradient,
                 RECT sprite, RECT bar, int travel, D3D_DRIVER_TYPE driver = D3D_DRIVER_TYPE_HARDWARE) {
        ComPtr<ID3D11Device> gpu;
        ComPtr<ID3D11DeviceContext> context;
        CHECK(D3D11CreateDevice(nullptr, driver, nullptr,
              D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
              &gpu, nullptr, &context));
        ComPtr<IDXGIDevice> dxgi;
        CHECK(gpu.As(&dxgi));
        CHECK(DCompositionCreateDevice(dxgi.Get(), IID_PPV_ARGS(&device)));
        CHECK(device->CreateTargetForHwnd(page, TRUE, &target));
        ComPtr<IWICImagingFactory> factory;
        CHECK(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
              IID_PPV_ARGS(&factory)));
        ComPtr<IDCompositionVisual> fill, root;
        CHECK(device->CreateVisual(&root));
        CHECK(device->CreateVisual(&file));
        CHECK(device->CreateVisual(&fill));
        origin = static_cast<float>(sprite.left);
        distance = static_cast<float>(travel);
        width = static_cast<float>(bar.right - bar.left);
        CHECK(image(factory.Get(), context.Get(), document, sprite.right - sprite.left,
                    sprite.bottom - sprite.top, file.Get()));
        CHECK(image(factory.Get(), context.Get(), gradient, bar.right - bar.left,
                    bar.bottom - bar.top, fill.Get()));
        CHECK(file->SetOffsetX(origin));
        CHECK(file->SetOffsetY(static_cast<float>(sprite.top)));
        CHECK(fill->SetOffsetX(static_cast<float>(bar.left)));
        CHECK(fill->SetOffsetY(static_cast<float>(bar.top)));
        CHECK(device->CreateRectangleClip(&clip));
        CHECK(clip->SetBottom(static_cast<float>(bar.bottom - bar.top)));
        CHECK(clip->SetRight(0.f));
        CHECK(fill->SetClip(clip.Get()));
        CHECK(root->AddVisual(fill.Get(), TRUE, nullptr));
        CHECK(root->AddVisual(file.Get(), TRUE, nullptr));
        CHECK(target->SetRoot(root.Get()));
        QueryPerformanceFrequency(&frequency);
        QueryPerformanceCounter(&stamp);
        return device->Commit();
    }

    HRESULT update(double fraction) {
        BOOL valid = FALSE;
        CHECK(device->CheckDeviceState(&valid));
        if (!valid) return DXGI_ERROR_DEVICE_REMOVED;
        if (fraction <= goal) return S_OK;
        LARGE_INTEGER now;
        QueryPerformanceCounter(&now);
        const double dt = double(now.QuadPart - stamp.QuadPart) / frequency.QuadPart;
        // Resume from the in-flight position. DWM samples both properties at display cadence.
        start = duration > dt ? start + (goal - start) * dt / duration : goal;
        goal = fraction;
        stamp = now;
        duration = std::clamp(dt, 0.025, 0.15);
        if (goal >= 1) {
            CHECK(file->SetOffsetX(origin + distance));
            CHECK(clip->SetRight(width));
        } else {
            auto ramp = [this](float base, float span, IDCompositionAnimation** out) -> HRESULT {
                CHECK(device->CreateAnimation(out));
                CHECK((*out)->AddCubic(0, float(base + span*start),
                      float(span*(goal-start)/duration), 0, 0));
                return (*out)->End(duration, float(base + span*goal));
            };
            ComPtr<IDCompositionAnimation> x, edge;
            CHECK(ramp(origin, distance, &x));
            CHECK(ramp(0, width, &edge));
            CHECK(file->SetOffsetX(x.Get()));
            CHECK(clip->SetRight(edge.Get()));
        }
        return device->Commit();
    }
};
Motion* motion = nullptr;
}

extern "C" void WINAPI StopMotion() {
    delete motion;
    motion = nullptr;
}

extern "C" HRESULT WINAPI StartMotion(HWND page, const wchar_t* document, const wchar_t* gradient,
        int x, int y, int w, int h, int travel, int bx, int by, int bw, int bh) {
    StopMotion();
    std::unique_ptr<Motion> next(new (std::nothrow) Motion{});
    if (!next) return E_OUTOFMEMORY;
    CHECK(next->init(page, document, gradient, {x,y,x+w,y+h}, {bx,by,bx+bw,by+bh}, travel));
    motion = next.release();
    return S_OK;
}

extern "C" HRESULT WINAPI MoveFileIcon(int current, int total) {
    if (!motion || total <= 0) return E_INVALIDARG;
    return motion->update(double(current) / total);
}
