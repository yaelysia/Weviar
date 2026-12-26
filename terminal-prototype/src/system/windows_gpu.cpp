// DXCore exposes hardware and integrated-adapter properties. Load dynamically
// so the binary also starts on Windows versions without DXCore.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <initguid.h>
#include <dxcore.h>
#include <vector>
#include <pdh.h>
#include <pdhmsg.h>
#pragma comment(lib, "pdh.lib")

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
                if (FAILED(list->GetAdapter(i, __uuidof(IDXCoreAdapter), reinterpret_cast<void**>(&adapter)))) {
                    success = 0;
                    continue;
                }
                bool hardware = false, integrated = true;
                size_t size = 0;
                if (FAILED(adapter->GetProperty(DXCoreAdapterProperty::IsHardware, sizeof(hardware), &hardware)) ||
                    (hardware && FAILED(adapter->GetProperty(DXCoreAdapterProperty::IsIntegrated, sizeof(integrated), &integrated)))) {
                    success = 0;
                } else if (hardware && !integrated) {
                    if (FAILED(adapter->GetPropertySize(DXCoreAdapterProperty::DriverDescription, &size)) || size <= 1 || size > 4096) {
                        success = 0;
                    } else {
                        std::vector<char> name(size, 0);
                        if (FAILED(adapter->GetProperty(DXCoreAdapterProperty::DriverDescription, size, name.data())) || !name[0]) {
                            success = 0;
                        } else {
                            size_t length = 0;
                            while (length < size && name[length]) ++length;
                            emit(name.data(), length, context);
                        }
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

// The Windows available counter already includes standby pages. Obtain the
// free+zero page list separately without counting it a second time.
extern "C" int wevia_free_memory(unsigned long long* bytes) {
    PDH_HQUERY query = nullptr;
    if (PdhOpenQueryW(nullptr, 0, &query) != ERROR_SUCCESS) return 0;
    PDH_HCOUNTER counter = nullptr;
    PDH_FMT_COUNTERVALUE value = {};
    const bool ok =
        PdhAddEnglishCounterW(query, L"\\Memory\\Free & Zero Page List Bytes", 0, &counter) == ERROR_SUCCESS &&
        PdhCollectQueryData(query) == ERROR_SUCCESS &&
        PdhGetFormattedCounterValue(counter, PDH_FMT_LARGE, nullptr, &value) == ERROR_SUCCESS &&
        (value.CStatus == PDH_CSTATUS_VALID_DATA || value.CStatus == PDH_CSTATUS_NEW_DATA) &&
        value.largeValue >= 0;
    if (ok) *bytes = static_cast<unsigned long long>(value.largeValue);
    PdhCloseQuery(query);
    return ok ? 1 : 0;
}
