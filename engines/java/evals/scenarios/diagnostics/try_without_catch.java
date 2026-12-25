class Main {
    void simple() {
        /*@simple*/try {
        }
    }

    void nested() {
        try {
            /*@nested*/try {
                System.out.println();
            }
        } finally {
            System.out.println();
        }
    }

    Runnable lambda = () -> {
        /*@lambda*/try {
            System.out.println();
        }
    };
}
//? diag try-without-catch-or-finally simple
//? diag try-without-catch-or-finally nested
//? diag try-without-catch-or-finally lambda
//? diag exact
