// DXCore exposes hardware and integrated-adapter properties. Load dynamically
// so the binary also starts on Windows versions without DXCore.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <initguid.h>
#include <dxcore.h>
#include <vector>

extern "C" int wevia_discrete_gpu(void (*emit)(const char*, size_t, void*), void* context) {
    HMODULE module = LoadLibraryExW(L"dxcore.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!module) return 0;
    using CreateFactory = HRESULT (WINAPI*)(REFIID, void**);
    auto create = reinterpret_cast<CreateFactory>(GetProcAddress(module, "DXCoreCreateAdapterFactory"));
    IDXCoreAdapterFactory* factory = nullptr;
    IDXCoreAdapterList* list = nullptr;
    int success = 0;
    if (create && SUCCEEDED(create(__uuidof(IDXCoreAdapterFactory), reinterpret_cast<void**>(&factory)))) {
        if (SUCCEEDED(factory->CreateAdapterList(1, &DXCORE_ADAPTER_ATTRIBUTE_D3D11_GRAPHICS,
                __uuidof(IDXCoreAdapterList), reinterpret_cast<void**>(&list)))) {
            success = 1;
            for (uint32_t i = 0; i < list->GetAdapterCount(); ++i) {
                IDXCoreAdapter* adapter = nullptr;
                if (FAILED(list->GetAdapter(i, __uuidof(IDXCoreAdapter), reinterpret_cast<void**>(&adapter)))) continue;
                bool hardware = false, integrated = true;
                size_t size = 0;
                if (SUCCEEDED(adapter->GetProperty(DXCoreAdapterProperty::IsHardware, sizeof(hardware), &hardware)) && hardware
                    && SUCCEEDED(adapter->GetProperty(DXCoreAdapterProperty::IsIntegrated, sizeof(integrated), &integrated)) && !integrated
                    && SUCCEEDED(adapter->GetPropertySize(DXCoreAdapterProperty::DriverDescription, &size)) && size > 1 && size <= 4096) {
                    std::vector<char> name(size, 0);
                    if (SUCCEEDED(adapter->GetProperty(DXCoreAdapterProperty::DriverDescription, size, name.data()))) {
                        size_t length = 0;
                        while (length < size && name[length]) ++length;
                        emit(name.data(), length, context);
                    }
                }
                adapter->Release();
            }
            list->Release();
        }
        factory->Release();
    }
    FreeLibrary(module);
    return success;
}
