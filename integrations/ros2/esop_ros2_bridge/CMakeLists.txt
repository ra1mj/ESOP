cmake_minimum_required(VERSION 3.16)
project(esop_ros2_bridge LANGUAGES NONE)

find_package(ament_cmake REQUIRED)
find_package(ament_cmake_python REQUIRED)
find_program(PROTOC protoc REQUIRED)

# Generate the binding from the same source as the Rust gateway. Stage the
# package in the build tree so neither install mode writes into the source.
set(schema_dir "${CMAKE_CURRENT_SOURCE_DIR}/../../../proto/esop/v1")
set(staged "${CMAKE_CURRENT_BINARY_DIR}/${PROJECT_NAME}")
file(MAKE_DIRECTORY "${staged}")
foreach(module __init__ bridge node)
  configure_file("${PROJECT_NAME}/${module}.py" "${staged}/${module}.py" COPYONLY)
endforeach()
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${schema_dir}/esop.proto")
execute_process(
  COMMAND "${PROTOC}" "--proto_path=${schema_dir}" "--python_out=${staged}" "${schema_dir}/esop.proto"
  RESULT_VARIABLE status
)
if(NOT status EQUAL 0)
  message(FATAL_ERROR "Cannot generate the ESOP v1 Python binding")
endif()

ament_python_install_package(${PROJECT_NAME} PACKAGE_DIR "${staged}")
install(PROGRAMS scripts/esop_bridge DESTINATION lib/${PROJECT_NAME})
install(DIRECTORY launch config DESTINATION share/${PROJECT_NAME})

if(BUILD_TESTING)
  find_package(ament_cmake_pytest REQUIRED)
  foreach(test_name test_bridge test_ros)
    ament_add_pytest_test(${test_name} test/${test_name}.py
      APPEND_ENV PYTHONPATH=${CMAKE_CURRENT_BINARY_DIR}
      WORKING_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}"
      TIMEOUT 45)
  endforeach()
endif()
ament_package()
