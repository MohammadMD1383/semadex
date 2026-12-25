//- /app/Counter.java
package app;

public class Counter {
    int val/*@value*/ue;

    int read() { return this.val/*@read*/ue; }

    void write() { this.val/*@write*/ue = 1; }

    void compound() { this.val/*@compound*/ue += 2; }

    void increment() { this.val/*@increment*/ue++; }

    void receiver(Counter other) { other.val/*@receiver*/ue = 3; }
}
//? usages value = read:read:field write:write:field compound:readWrite:field increment:readWrite:field receiver:write:field
//? usages value declare = value:unknown:field read write compound increment receiver
//? usages all value complete:true = read write compound increment receiver
//? diag none
