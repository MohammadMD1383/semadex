import java.io.FileNotFoundException;
import java.io.IOException;

class Base {
    void narrowing() throws Exception {}
    void unchecked() throws IOException {}
    void nothing() throws Exception {}
}

class Child extends Base {
    @Override void narrowing() throws IOException {}
    @Override void unchecked() throws RuntimeException, Error {}
    @Override void nothing() {}
}

interface Service {
    void run() throws IOException;
}

class Impl implements Service {
    @Override public void run() throws FileNotFoundException {}
}

class GenericBase<T extends Exception> {
    void handle() throws T {}
}

class GenericChild extends GenericBase<Exception> {
    @Override void handle() throws IOException {}
}
//? diag none
