plugins { `java-library` }
group = "composite"
version = "1.0"
dependencies { implementation("composite:util:1.0") }

val main by sourceSets.getting
sourceSets.create("java16") { compileClasspath += main.output }
