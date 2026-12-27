#!/usr/bin/env python3
"""Runs kotlin-analyzer.init.gradle on fixtures/multiplatform and
fixtures/composite and checks the models it exports. Needs Gradle 9 (GRADLE, else `gradle` on the PATH) and the
network for the Kotlin plugin, so it isn't part of `cargo xtask check`:

    python3 -I editors/gradle/test_init_script.py

The fixture turns the configuration cache on with problems=fail, as many
builds do: the export must run with it off.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
INIT_SCRIPT = HERE / "kotlin-analyzer.init.gradle"
EXPORT_ARGUMENTS = [
    "--quiet",
    "--no-configuration-cache",
    "-Dorg.gradle.isolated-projects=false",
    "-Dorg.gradle.unsafe.isolated-projects=false",
]


def exported_model(fixture: str, root: str = ".", prepare=lambda copy: None) -> dict:
    """The model exported from the fixture's build at `root` (relative to
    the fixture), after `prepare` got the fixture's copy."""
    gradle = os.environ.get("GRADLE") or shutil.which("gradle")
    if gradle is None:
        raise unittest.SkipTest("no Gradle: set GRADLE or put gradle on the PATH")
    with tempfile.TemporaryDirectory() as scratch:
        copy = Path(scratch) / fixture
        shutil.copytree(FIXTURES / fixture, copy)
        prepare(copy)
        build = copy / root
        output = Path(scratch) / "project.json"
        subprocess.run(
            [gradle, *EXPORT_ARGUMENTS, "--init-script", str(INIT_SCRIPT), "kotlinAnalyzerModel",
             f"-PkotlinAnalyzerOutput={output}"],
            cwd=build, check=True, timeout=900,
        )
        return json.loads(output.read_text())


class MultiplatformExportTest(unittest.TestCase):
    model: dict

    @classmethod
    def setUpClass(cls) -> None:
        cls.model = exported_model("multiplatform")

    def source_set(self, module: str, name: str) -> dict:
        found = next(module_entry for module_entry in self.model["modules"] if module_entry["path"] == module)
        return next(entry for entry in found["sourceSets"] if entry["name"] == name)

    def dependencies(self, module: str, name: str) -> set[str]:
        return {
            f"{dependency['module']}/{dependency['sourceSet']}"
            for dependency in self.source_set(module, name)["moduleDependencies"]
        }

    def libraries(self, module: str, name: str) -> set[str]:
        return {library["coordinates"].split(":")[1] for library in self.source_set(module, name)["libraries"]}

    def test_source_sets_have_their_kind_and_directories(self) -> None:
        self.assertEqual(self.source_set(":core", "commonMain")["kind"], "main")
        self.assertEqual(self.source_set(":core", "jvmTest")["kind"], "test")
        directories = self.source_set(":core", "jvmMain")["sourceDirectories"]
        self.assertTrue(any(directory.endswith("core/src/jvmMain/kotlin") for directory in directories), directories)

    def test_modules_name_their_build_directory(self) -> None:
        core = next(module_entry for module_entry in self.model["modules"] if module_entry["path"] == ":core")
        self.assertEqual(core["buildDirectory"], str(Path(core["directory"]) / "build"))

    def test_platform_code_sees_what_it_is_built_on_and_common_code_sees_no_platform(self) -> None:
        self.assertEqual(self.dependencies(":core", "commonMain"), set())
        self.assertIn(":core/commonMain", self.dependencies(":core", "jvmMain"))
        self.assertIn(":core/webMain", self.dependencies(":core", "jsMain"))

    def test_a_test_sees_the_main_code_every_one_of_its_compilations_tests(self) -> None:
        self.assertEqual(self.dependencies(":core", "commonTest"), {":core/commonMain"})
        self.assertTrue({":core/jvmMain", ":core/commonMain", ":core/commonTest"} <= self.dependencies(":core", "jvmTest"))

    def test_project_dependencies_reach_the_other_modules_source_sets(self) -> None:
        self.assertIn(":core/commonMain", self.dependencies(":app", "commonMain"))
        self.assertIn(":core/jvmMain", self.dependencies(":app", "jvmMain"))
        # A test sees the other project's main code of its own platform.
        self.assertIn(":core/jvmMain", self.dependencies(":app", "jvmTest"))
        self.assertNotIn(":core/jvmMain", self.dependencies(":app", "commonTest"))
        self.assertTrue({":core/commonMain", ":core/jvmMain"} <= self.dependencies(":server", "main"))

    def test_only_code_built_for_the_jvm_is_on_the_jvm(self) -> None:
        self.assertEqual(self.source_set(":core", "jvmMain")["platform"], "jvm")
        self.assertEqual(self.source_set(":core", "commonMain")["platform"], "jvm")
        self.assertEqual(self.source_set(":core", "jsMain")["platform"], "other")
        self.assertEqual(self.source_set(":core", "webMain")["platform"], "other")

    def test_jvm_built_code_gets_jvm_libraries_and_the_rest_those_of_its_platform(self) -> None:
        self.assertIn("kotlin-stdlib", self.libraries(":core", "commonMain"))
        self.assertIn("kotlin-test", self.libraries(":core", "commonTest"))
        self.assertEqual(self.libraries(":core", "jsMain"), {"kotlin-stdlib-js", "kotlin-dom-api-compat"})
        self.assertEqual(self.source_set(":core", "jsMain")["classpath"], "complete")
        self.assertIn("kotlin-stdlib", self.libraries(":server", "main"))

    def test_a_classpath_that_cannot_resolve_does_not_stop_the_export(self) -> None:
        # :legacy asks for a JDK 9 toolchain, which isn't installed: its
        # classpath is partial, which the model says.
        self.assertEqual(self.source_set(":legacy", "main")["libraries"], [])
        self.assertEqual(self.source_set(":legacy", "main")["classpath"], "partial")
        self.assertEqual(self.source_set(":server", "main")["classpath"], "complete")
        self.assertIn("kotlin-stdlib", self.libraries(":server", "main"))

    def test_compiler_options_are_exported_per_source_set(self) -> None:
        server = self.source_set(":server", "main")["compilerOptions"]
        self.assertTrue(server["warningsAsErrors"])
        self.assertIn("kotlin.ExperimentalStdlibApi", server["optIn"])
        self.assertEqual(server["warningLevels"], {"UNUSED_VARIABLE": "disabled"})
        # Unset, the API version is the plugin's own: `2.3`, never empty.
        self.assertRegex(server["apiVersion"], r"^\d+\.\d+$")
        self.assertRegex(server["languageVersion"], r"^\d+\.\d+$")
        core = self.source_set(":core", "commonMain")["compilerOptions"]
        self.assertFalse(core["warningsAsErrors"])
        self.assertEqual(core["warningLevels"], {})
        self.assertIn("compilerOptions", self.source_set(":core", "jsMain"))
        # languageSettings.optIn counts too.
        self.assertIn("kotlin.ExperimentalStdlibApi", core["optIn"])


def write_local_jar(copy: Path) -> None:
    """The jar `:app` depends on as a file: a class in a ZIP."""
    jar = copy / "main" / "libs" / "local.jar"
    jar.parent.mkdir(parents=True)
    with zipfile.ZipFile(jar, "w") as archive:
        archive.writestr("local/Local.class", b"")


class CompositeExportTest(unittest.TestCase):
    model: dict

    @classmethod
    def setUpClass(cls) -> None:
        cls.model = exported_model("composite", root="main", prepare=write_local_jar)

    def module(self, path: str) -> dict:
        return next(module_entry for module_entry in self.model["modules"] if module_entry["path"] == path)

    def main_source_set(self, path: str) -> dict:
        return next(entry for entry in self.module(path)["sourceSets"] if entry["name"] == "main")

    def test_included_builds_modules_are_exported_by_their_build_tree_path(self) -> None:
        paths = {module_entry["path"] for module_entry in self.model["modules"]}
        self.assertTrue({":", ":app", ":build-logic", ":shared", ":shared:lib", ":third", ":third:util"} <= paths, paths)
        self.assertTrue(self.module(":shared:lib")["directory"].endswith("shared/lib"))

    def test_a_dependency_an_included_build_substitutes_reaches_its_project(self) -> None:
        def dependencies(path: str) -> set[str]:
            return {dependency["module"] for dependency in self.main_source_set(path)["moduleDependencies"]}
        self.assertIn(":shared:lib", dependencies(":app"))
        self.assertIn(":third:util", dependencies(":shared:lib"))
        coordinates = {library["coordinates"] for library in self.main_source_set(":app")["libraries"]}
        self.assertNotIn("composite:lib:1.0", coordinates)

    def test_a_source_set_sees_the_one_it_is_compiled_with(self) -> None:
        source_sets = {entry["name"]: entry for entry in self.module(":shared:lib")["sourceSets"]}
        self.assertIn({"module": ":shared:lib", "sourceSet": "main"}, source_sets["java16"]["moduleDependencies"])
        self.assertNotIn({"module": ":shared:lib", "sourceSet": "java16"}, source_sets["main"]["moduleDependencies"])

    def test_file_dependencies_are_libraries_without_coordinates(self) -> None:
        jars = {Path(library["jar"]).name: library["coordinates"] for library in self.main_source_set(":app")["libraries"]}
        self.assertIn("local.jar", jars)
        self.assertIsNone(jars["local.jar"])
        build_logic = {Path(library["jar"]).name for library in self.main_source_set(":build-logic")["libraries"]}
        self.assertTrue(any(name.startswith("gradle-api-") for name in build_logic), build_logic)


if __name__ == "__main__":
    unittest.main()
