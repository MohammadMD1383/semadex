// A composite build: a plugin build inside the root, an included build
// beside it that includes a third one, each substituting a dependency.
pluginManagement { includeBuild("build-logic") }
rootProject.name = "main"
include(":app")
includeBuild("../shared")
