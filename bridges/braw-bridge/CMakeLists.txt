cmake_minimum_required(VERSION 3.20)
project(braw_bridge VERSION 0.3.0 LANGUAGES CXX)

# Blackmagic's licence does not allow the SDK itself to be redistributed, so it is
# never committed to this repository. Point BRAW_SDK_DIR at the folder that holds
# Linux/, Win/ and Mac/ (the "Blackmagic RAW SDK" folder an installer puts on disk).
set(BRAW_SDK_DIR "$ENV{BRAW_SDK_DIR}" CACHE PATH "Blackmagic RAW SDK folder (contains Linux/, Win/, Mac/)")
if(NOT BRAW_SDK_DIR)
  foreach(candidate
      "/usr/lib64/blackmagic/BlackmagicRAWSDK"
      "/usr/lib/blackmagic/BlackmagicRAWSDK"
      "/opt/blackmagic/BlackmagicRAWSDK"
      "C:/Program Files (x86)/Blackmagic Design/Blackmagic RAW/Blackmagic RAW SDK"
      "C:/Program Files/Blackmagic Design/Blackmagic RAW/Blackmagic RAW SDK"
      "/Applications/Blackmagic RAW/Blackmagic RAW SDK")
    if(EXISTS "${candidate}")
      set(BRAW_SDK_DIR "${candidate}" CACHE PATH "" FORCE)
      break()
    endif()
  endforeach()
endif()
if(NOT BRAW_SDK_DIR OR NOT EXISTS "${BRAW_SDK_DIR}")
  message(FATAL_ERROR "Blackmagic RAW SDK not found. Configure with -DBRAW_SDK_DIR=/path/to/BlackmagicRAWSDK")
endif()
message(STATUS "Blackmagic RAW SDK: ${BRAW_SDK_DIR}")

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

add_executable(braw-bridge src/main.cpp)
target_compile_definitions(braw-bridge PRIVATE BRAW_BRIDGE_VERSION="${PROJECT_VERSION}")

if(WIN32)
  set(sdk_platform "${BRAW_SDK_DIR}/Win")
  set(sdk_libs "${sdk_platform}/Libraries")
  if(CMAKE_SYSTEM_PROCESSOR MATCHES "ARM64|arm64|aarch64")
    set(sdk_libs "${sdk_libs}/ARM64")
  endif()
  # The Windows SDK ships an IDL file; MIDL turns it into the header and the IID table.
  find_program(MIDL_EXE midl)
  if(NOT MIDL_EXE)
    message(FATAL_ERROR "midl.exe not found. Run this from \"Developer PowerShell for VS 2022\" "
                        "(Start menu), not a normal PowerShell window.")
  endif()
  set(gen "${CMAKE_CURRENT_BINARY_DIR}/generated")
  file(MAKE_DIRECTORY "${gen}")
  add_custom_command(
    OUTPUT "${gen}/BlackmagicRawAPI.h" "${gen}/BlackmagicRawAPI_i.c"
    COMMAND "${MIDL_EXE}" /nologo /env x64 /h BlackmagicRawAPI.h /iid BlackmagicRawAPI_i.c /tlb BlackmagicRawAPI.tlb
            /out "${gen}" "${sdk_platform}/Include/BlackmagicRawAPI.idl"
    DEPENDS "${sdk_platform}/Include/BlackmagicRawAPI.idl"
    COMMENT "MIDL: BlackmagicRawAPI.idl")
  target_sources(braw-bridge PRIVATE
    "${gen}/BlackmagicRawAPI_i.c"
    "${sdk_platform}/Include/BlackmagicRawAPIDispatch.cpp")
  set_source_files_properties("${gen}/BlackmagicRawAPI_i.c" PROPERTIES LANGUAGE CXX)
  target_include_directories(braw-bridge PRIVATE "${gen}" "${sdk_platform}/Include")
  target_compile_definitions(braw-bridge PRIVATE _CRT_SECURE_NO_WARNINGS UNICODE _UNICODE)
  target_link_libraries(braw-bridge PRIVATE ole32 oleaut32)
  if(MSVC)
    target_compile_options(braw-bridge PRIVATE /W4 /permissive- /EHsc)
    # One self-contained exe: no dependency on the Visual C++ runtime installer.
    set_property(TARGET braw-bridge PROPERTY MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
  endif()
  set(sdk_runtime_files BlackmagicRawAPI.dll DecoderCUDA.dll DecoderOpenCL.dll
                        InstructionSetServicesAVX.dll InstructionSetServicesAVX2.dll)
elseif(APPLE)
  set(sdk_platform "${BRAW_SDK_DIR}/Mac")
  set(sdk_libs "${sdk_platform}/Libraries")
  target_sources(braw-bridge PRIVATE "${sdk_platform}/Include/BlackmagicRawAPIDispatch.cpp")
  target_include_directories(braw-bridge PRIVATE "${sdk_platform}/Include")
  target_link_libraries(braw-bridge PRIVATE "-framework CoreFoundation")
  target_compile_options(braw-bridge PRIVATE -Wall -Wextra)
  set(sdk_runtime_files BlackmagicRawAPI.framework)
else()
  set(sdk_platform "${BRAW_SDK_DIR}/Linux")
  set(sdk_libs "${sdk_platform}/Libraries")
  target_sources(braw-bridge PRIVATE "${sdk_platform}/Include/BlackmagicRawAPIDispatch.cpp")
  target_include_directories(braw-bridge PRIVATE "${sdk_platform}/Include")
  find_package(Threads REQUIRED)
  target_link_libraries(braw-bridge PRIVATE Threads::Threads ${CMAKE_DL_LIBS})
  target_compile_options(braw-bridge PRIVATE -Wall -Wextra)
  set(sdk_runtime_files libBlackmagicRawAPI.so libDecoderCUDA.so libDecoderOpenCL.so
                        libInstructionSetServicesAVX.so libInstructionSetServicesAVX2.so)
endif()

# The SDK headers produce warnings we can't fix; keep them out of our own output.
set_source_files_properties("${sdk_platform}/Include/BlackmagicRawAPIDispatch.cpp" PROPERTIES COMPILE_OPTIONS "-w")
if(MSVC)
  set_source_files_properties("${sdk_platform}/Include/BlackmagicRawAPIDispatch.cpp" PROPERTIES COMPILE_OPTIONS "/w")
endif()

# Last-resort search path baked into the binary: the SDK it was built against.
target_compile_definitions(braw-bridge PRIVATE BRAW_DEFAULT_LIB_DIR="${sdk_libs}/")

# Copy the SDK's runtime libraries into BlackmagicRawAPI/ next to the executable.
# That is the folder the SDK's own loader looks in first, so the build output
# folder can be shipped as-is. (The licence allows redistributing these libraries.)
foreach(f IN LISTS sdk_runtime_files)
  if(EXISTS "${sdk_libs}/${f}")
    add_custom_command(TARGET braw-bridge POST_BUILD
      COMMAND ${CMAKE_COMMAND} -E make_directory "$<TARGET_FILE_DIR:braw-bridge>/BlackmagicRawAPI"
      COMMAND ${CMAKE_COMMAND} -E copy_if_different "${sdk_libs}/${f}" "$<TARGET_FILE_DIR:braw-bridge>/BlackmagicRawAPI/${f}")
  endif()
endforeach()

install(TARGETS braw-bridge RUNTIME DESTINATION .)
install(DIRECTORY "$<TARGET_FILE_DIR:braw-bridge>/BlackmagicRawAPI" DESTINATION .)
