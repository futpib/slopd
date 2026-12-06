import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:slopd_control/control.dart';
import 'package:slopd_control/events_page.dart';
import 'package:slopd_control/ui.dart';

void main() {
  for (final size in [const Size(412, 800), const Size(760, 360)]) {
    for (final wait in [false, true]) {
      testWidgets('${wait ? 'wait' : 'listen'} stays reachable at $size', (
        tester,
      ) async {
        tester.view.devicePixelRatio = 1;
        tester.view.physicalSize = size;
        addTearDown(tester.view.resetDevicePixelRatio);
        addTearDown(tester.view.resetPhysicalSize);
        final fake = _EventsApi();
        final api = ControlConnection(fake, () async => fake);
        addTearDown(() async {
          await tester.pumpWidget(const SizedBox.shrink());
          await api.close();
          api.dispose();
        });
        await tester.pumpWidget(
          MaterialApp(
            theme: appTheme(Brightness.light),
            home: EventsPage(api: api),
          ),
        );
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        if (wait) {
          await tester.tap(
            find.descendant(
              of: find.byType(SegmentedButton<bool>),
              matching: find.text('Wait'),
            ),
          );
          await tester.pumpAndSettle();
        }
        final field = find.widgetWithText(TextField, 'Pane ID');
        await tester.ensureVisible(field);
        await tester.enterText(field, '%7');
        tester.view.viewInsets = FakeViewPadding(
          bottom: size.height > 400 ? 300 : 180,
        );
        addTearDown(tester.view.resetViewInsets);
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        if (wait) {
          final timeout = find.widgetWithText(
            TextField,
            'Wait timeout (seconds, 0 disables)',
          );
          await tester.ensureVisible(timeout);
          await tester.enterText(timeout, '15');
          await tester.pumpAndSettle();
          expect(tester.takeException(), isNull);
        }
        final action = find.widgetWithText(
          FilledButton,
          wait ? 'Wait' : 'Listen',
        );
        expect(action.hitTestable(), findsOneWidget);
        await tester.tap(action);
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        expect(fake.arguments!.first, wait ? 'wait' : 'listen');
        expect(fake.arguments, contains('%7'));
        if (wait) expect(fake.arguments, contains('15'));
        expect(find.widgetWithText(TextField, 'Pane ID'), findsNothing);
        final stop = find.widgetWithText(FilledButton, 'Stop');
        expect(stop.hitTestable(), findsOneWidget);
        tester.view.resetViewInsets();
        fake.lines.add(
          jsonEncode({
            'event_type': 'ready',
            'source': 'daemon',
            'payload': {'text': 'Agent is ready'},
          }),
        );
        await tester.pumpAndSettle();
        expect(find.text('Agent is ready').hitTestable(), findsOneWidget);
        expect(find.text('1 event'), findsOneWidget);
        expect(stop.hitTestable(), findsOneWidget);
        await tester.tap(stop);
        await tester.pumpAndSettle();
        expect(fake.stopped, isTrue);
        await tester.tap(find.byType(ExpansionTile));
        await tester.pumpAndSettle();
        expect(tester.widget<TextField>(field).controller!.text, '%7');
        expect(tester.takeException(), isNull);
      });
    }
  }
}

class _EventsApi implements ControlApi {
  final lines = StreamController<String>.broadcast();
  final done = Completer<int>();
  List<String>? arguments;
  bool stopped = false;

  @override
  Future<CommandStream> openStream(List<String> arguments) async {
    this.arguments = arguments;
    return CommandStream(
      lines: lines.stream,
      errors: const Stream.empty(),
      done: done.future,
      close: () {
        stopped = true;
        if (!done.isCompleted) done.complete(0);
      },
    );
  }

  @override
  Future<CommandResult> command(
    List<String> arguments, {
    Duration timeout = const Duration(seconds: 45),
  }) => throw UnimplementedError();

  @override
  Future<void> close() async {
    await lines.close();
  }
}
