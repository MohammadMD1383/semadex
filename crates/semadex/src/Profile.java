import java.nio.file.Path;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.stream.Collectors;
import jdk.jfr.consumer.RecordedClass;
import jdk.jfr.consumer.RecordedEvent;
import jdk.jfr.consumer.RecordedFrame;
import jdk.jfr.consumer.RecordedStackTrace;
import jdk.jfr.consumer.RecordingFile;

/** Sums up recordings of Flight Recorder for semadex, which starts this from its source. */
class Profile {
    static final Map<String, Integer> frames = new LinkedHashMap<>();

    /** The places of a stack by number, the innermost first. */
    static String stack(RecordedEvent event) {
        RecordedStackTrace trace = event.getStackTrace();
        if (trace == null) {
            return "";
        }
        return trace.getFrames().stream().filter(RecordedFrame::isJavaFrame).map(f -> {
            String place = f.getMethod().getType().getName() + "\t" + f.getMethod().getName() + "\t" + f.getLineNumber();
            return String.valueOf(frames.computeIfAbsent(place, p -> frames.size()));
        }).collect(Collectors.joining(" "));
    }

    static long number(RecordedEvent event, String field) {
        return event.hasField(field) ? event.getLong(field) : 0;
    }

    public static void main(String[] files) throws Exception {
        for (String file : files) {
            Map<String, Long> sums = new HashMap<>();
            String program = "";
            long collecting = 0;
            long memory = 0;
            try (RecordingFile recording = new RecordingFile(Path.of(file))) {
                while (recording.hasMoreEvents()) {
                    RecordedEvent event = recording.readEvent();
                    String type = event.getEventType().getName();
                    if (type.equals("jdk.ExecutionSample")) {
                        sums.merge("run\t\t" + stack(event), 1L, Long::sum);
                    } else if (type.equals("jdk.ObjectAllocationSample")) {
                        RecordedClass made = event.getClass("objectClass");
                        sums.merge("new\t" + (made == null ? "" : made.getName()) + "\t" + stack(event), number(event, "weight"), Long::sum);
                    } else if (type.equals("jdk.JavaMonitorEnter")) {
                        sums.merge("wait\t\t" + stack(event), event.getDuration().toNanos(), Long::sum);
                    } else if (type.equals("jdk.GarbageCollection")) {
                        collecting += event.getDuration("sumOfPauses").toNanos();
                    } else if (type.equals("jdk.GCHeapSummary")) {
                        memory = Math.max(memory, number(event, "heapUsed"));
                    } else if (type.equals("jdk.JVMInformation")) {
                        program = String.valueOf(event.getString("javaArguments"));
                    }
                }
            }
            System.out.println("file\t" + collecting + "\t" + memory + "\t" + program.replaceAll("\\s+", " "));
            sums.forEach((what, sum) -> System.out.println("sum\t" + sum + "\t" + what));
        }
        frames.forEach((place, id) -> System.out.println("frame\t" + id + "\t" + place));
    }
}
