# Spike (2026-12-19, design §2.36): llama.cpp's server-context library
# behind a thin adapter, against a lean loop over llama.h + mtmd + common.
# Not part of the build; removed before the work lands on main.
#
# Three programs, each linked statically against the same llama.cpp build:
#   spike-base:   what the memory embedder already links (llama, mtmd)
#   spike-lean:   base + what a lean chat loop needs from common
#   spike-server: base + the server-context adapter (no HTTP)
# The difference of their stripped, dead-stripped sizes is what each
# approach adds to a binary.

cmake_minimum_required(VERSION 3.14)
project(stitch-local-engine-spike C CXX)
set(CMAKE_CXX_STANDARD 17)

set(LLAMA ${CMAKE_CURRENT_SOURCE_DIR}/../../crates/stitch-llama/llama.cpp CACHE PATH "llama.cpp")
add_subdirectory(${LLAMA} llama EXCLUDE_FROM_ALL)

add_executable(spike-base base.cpp)
target_include_directories(spike-base PRIVATE ${LLAMA}/tools/mtmd)
target_link_libraries(spike-base PRIVATE mtmd llama)

add_executable(spike-lean lean.cpp)
target_include_directories(spike-lean PRIVATE ${LLAMA}/tools/mtmd ${LLAMA}/common)
target_link_libraries(spike-lean PRIVATE llama-common mtmd llama)

add_executable(spike-server server.cpp)
target_include_directories(spike-server PRIVATE ${LLAMA}/tools/server ${LLAMA}/tools/mtmd ${LLAMA}/common ${LLAMA})
target_link_libraries(spike-server PRIVATE server-context llama-common mtmd llama)

if(APPLE)
  set(STRIP_FLAGS "-Wl,-dead_strip")
else()
  set(STRIP_FLAGS "-Wl,--gc-sections")
endif()
foreach(t spike-base spike-lean spike-server)
  target_link_options(${t} PRIVATE ${STRIP_FLAGS})
endforeach()
