plugins { java }
dependencies {
    implementation("composite:lib:1.0")
    implementation(files("../libs/local.jar"))
}
